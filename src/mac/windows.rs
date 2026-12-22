//! macOS window discovery (ScreenCaptureKit) and best-effort AX auto-raise /
//! AX auto-resize (`AXUIElement`).

use super::ffi::*;
use super::stream;
use crate::window_mode::{Rect, WindowInfo, WindowTarget};
use objc2::rc::Retained;
#[allow(deprecated)]
use objc2_app_kit::{NSApplicationActivationOptions, NSRunningApplication, NSWorkspace};
use objc2_screen_capture_kit::SCWindow;
use std::ffi::{c_void, CString};
use std::ptr;

/// Whether Accessibility permission is currently granted (needed for AX auto-raise
/// and AX auto-resize; window capture itself only needs Screen Recording).
pub fn ax_trusted() -> bool {
    unsafe { AXIsProcessTrusted() }
}

fn is_system_chrome_app(name: &str) -> bool {
    matches!(
        name,
        "Window Server"
            | "Dock"
            | "Control Center"
            | "Notification Center"
            | "Wallpaper"
            | "Spotlight"
    )
}

fn window_info(w: &SCWindow) -> Option<WindowInfo> {
    let layer = unsafe { w.windowLayer() };
    if layer != 0 || !unsafe { w.isOnScreen() } {
        return None;
    }
    let frame = unsafe { w.frame() };
    if frame.size.width < 50.0 || frame.size.height < 50.0 {
        return None;
    }
    let title = unsafe { w.title() }
        .map(|s| s.to_string())
        .unwrap_or_default();
    if title.trim().is_empty() {
        return None;
    }
    let app_obj = unsafe { w.owningApplication() }?;
    let app = unsafe { app_obj.applicationName() }.to_string();
    if is_system_chrome_app(&app) {
        return None;
    }
    let pid = unsafe { app_obj.processID() };
    let id = unsafe { w.windowID() };
    Some(WindowInfo {
        id,
        title,
        app,
        pid,
        x: frame.origin.x,
        y: frame.origin.y,
        w: frame.size.width,
        h: frame.size.height,
    })
}

/// Lists shareable layer-0 on-screen titled windows via ScreenCaptureKit.
pub fn list_windows() -> Result<Vec<WindowInfo>, String> {
    let content = stream::shareable_content()?;
    let mut out = Vec::new();
    for w in unsafe { content.windows() }.iter() {
        if let Some(info) = window_info(&w) {
            out.push(info);
        }
    }
    Ok(out)
}

/// Returns the PID of the currently frontmost macOS application, if any.
pub fn frontmost_pid() -> Option<i32> {
    let ws = NSWorkspace::sharedWorkspace();
    ws.frontmostApplication().map(|a| a.processIdentifier())
}

/// Resolves `target` to a live `SCWindow` plus its `WindowInfo`.
pub fn find_sc_window(target: WindowTarget) -> Result<Option<(Retained<SCWindow>, WindowInfo)>, String> {
    let content = stream::shareable_content()?;
    let windows = unsafe { content.windows() };
    match target {
        WindowTarget::Pin(id) => {
            for w in windows.iter() {
                if unsafe { w.windowID() } == id {
                    let frame = unsafe { w.frame() };
                    if !unsafe { w.isOnScreen() } || frame.size.width < 32.0 || frame.size.height < 32.0 {
                        return Ok(None);
                    }
                    let title = unsafe { w.title() }
                        .map(|s| s.to_string())
                        .unwrap_or_default();
                    let (app, pid) = match unsafe { w.owningApplication() } {
                        Some(a) => (unsafe { a.applicationName() }.to_string(), unsafe { a.processID() }),
                        None => (String::new(), 0),
                    };
                    let info = WindowInfo {
                        id,
                        title,
                        app,
                        pid,
                        x: frame.origin.x,
                        y: frame.origin.y,
                        w: frame.size.width,
                        h: frame.size.height,
                    };
                    return Ok(Some((w, info)));
                }
            }
            Ok(None)
        }
        WindowTarget::Follow => {
            let front = frontmost_pid();
            let mut fallback: Option<(Retained<SCWindow>, WindowInfo)> = None;
            for w in windows.iter() {
                let Some(info) = window_info(&w) else {
                    continue;
                };
                if front == Some(info.pid) {
                    return Ok(Some((w, info)));
                }
                if fallback.is_none() {
                    fallback = Some((w, info));
                }
            }
            Ok(fallback)
        }
    }
}

/// Visible display bounds (in global top-left CG points) for the display containing
/// `r`'s center, inset by 25 pt at the top of the main display for the menu bar.
pub fn visible_bounds_for_rect(r: Rect) -> Rect {
    let cx = r.x + r.w * 0.5;
    let cy = r.y + r.h * 0.5;
    let displays = super::active_displays();
    let pick = displays
        .into_iter()
        .find(|&d| {
            let b = unsafe { CGDisplayBounds(d) };
            cx >= b.origin.x
                && cx <= b.origin.x + b.size.width
                && cy >= b.origin.y
                && cy <= b.origin.y + b.size.height
        })
        .unwrap_or_else(super::display);
    let b = unsafe { CGDisplayBounds(pick) };
    let menu_inset = if b.origin.y.abs() < 1.0 { 25.0 } else { 0.0 };
    Rect {
        x: b.origin.x,
        y: b.origin.y + menu_inset,
        w: b.size.width,
        h: (b.size.height - menu_inset).max(200.0),
    }
}

unsafe fn cf_str(s: &str) -> CFStringRef {
    let c = CString::new(s).unwrap();
    CFStringCreateWithCString(ptr::null(), c.as_ptr(), kCFStringEncodingUTF8)
}

unsafe fn ax_copy_attr(el: AXUIElementRef, attr: &str) -> Option<CFTypeRef> {
    let k = cf_str(attr);
    let mut val: CFTypeRef = ptr::null();
    let err = AXUIElementCopyAttributeValue(el, k, &mut val);
    CFRelease(k);
    if err == 0 && !val.is_null() {
        Some(val)
    } else {
        None
    }
}

unsafe fn ax_window_rect(win: AXUIElementRef) -> Option<Rect> {
    let pos_v = ax_copy_attr(win, "AXPosition")?;
    let mut pt = CGPoint::default();
    let ok_p = AXValueGetValue(pos_v as AXValueRef, kAXValueCGPointType, &mut pt as *mut _ as *mut c_void);
    CFRelease(pos_v);
    if !ok_p {
        return None;
    }
    let sz_v = ax_copy_attr(win, "AXSize")?;
    let mut sz = CGSize::default();
    let ok_s = AXValueGetValue(sz_v as AXValueRef, kAXValueCGSizeType, &mut sz as *mut _ as *mut c_void);
    CFRelease(sz_v);
    if !ok_s {
        return None;
    }
    Some(Rect::new(pt.x, pt.y, sz.width, sz.height))
}

/// Finds the best matching retained `AXUIElementRef` window for `(pid, title, approx)`.
/// Caller must `CFRelease` the returned element.
unsafe fn find_ax_window(pid: i32, title: &str, approx: Rect) -> Option<AXUIElementRef> {
    if pid <= 0 {
        return None;
    }
    let app = AXUIElementCreateApplication(pid);
    if app.is_null() {
        return None;
    }
    let list = match ax_copy_attr(app, "AXWindows") {
        Some(v) => v,
        None => {
            CFRelease(app as CFTypeRef);
            return None;
        }
    };
    let n = CFArrayGetCount(list);
    let mut best: Option<(AXUIElementRef, f64)> = None;
    for i in 0..n {
        let win = CFArrayGetValueAtIndex(list, i) as AXUIElementRef;
        if win.is_null() {
            continue;
        }
        let w_title = ax_copy_attr(win, "AXTitle")
            .map(|v| {
                let s = cf_string(v);
                CFRelease(v);
                s
            })
            .unwrap_or_default();
        let rect_dist = ax_window_rect(win)
            .map(|r| {
                (r.x - approx.x).abs()
                    + (r.y - approx.y).abs()
                    + (r.w - approx.w).abs()
                    + (r.h - approx.h).abs()
            })
            .unwrap_or(10_000.0);
        let title_penalty = if !title.is_empty() && w_title == title {
            0.0
        } else if !title.is_empty() && w_title.contains(title) {
            50.0
        } else {
            500.0
        };
        let score = title_penalty + rect_dist;
        if best.is_none_or(|(_, s)| score < s) {
            best = Some((win, score));
        }
    }
    let chosen = best.map(|(w, _)| {
        CFRetain(w as CFTypeRef);
        w
    });
    CFRelease(list);
    CFRelease(app as CFTypeRef);
    chosen
}

/// Best-effort auto-raise: activates the owning app and raises the target window
/// via Accessibility. Returns `false` silently if AX is not granted or unavailable.
pub fn raise_window(pid: i32, title: &str, approx: Rect) -> bool {
    if !ax_trusted() || pid <= 0 {
        return false;
    }
    #[allow(deprecated)]
    if let Some(app) = NSRunningApplication::runningApplicationWithProcessIdentifier(pid) {
        app.activateWithOptions(NSApplicationActivationOptions::ActivateIgnoringOtherApps);
    }
    unsafe {
        let Some(win) = find_ax_window(pid, title, approx) else {
            return false;
        };
        let raise = cf_str("AXRaise");
        let err = AXUIElementPerformAction(win, raise);
        CFRelease(raise);
        CFRelease(win as CFTypeRef);
        err == 0
    }
}

/// Best-effort AX window move+resize. Returns `true` if AX accepted the new frame.
pub fn set_window_frame(pid: i32, title: &str, approx: Rect, target: Rect) -> bool {
    if !ax_trusted() || pid <= 0 {
        return false;
    }
    unsafe {
        let Some(win) = find_ax_window(pid, title, approx) else {
            return false;
        };
        let pos_attr = cf_str("AXPosition");
        let sz_attr = cf_str("AXSize");
        let pt = CGPoint { x: target.x, y: target.y };
        let sz = CGSize { width: target.w, height: target.h };
        let pos_val = AXValueCreate(kAXValueCGPointType, &pt as *const _ as *const c_void);
        let sz_val = AXValueCreate(kAXValueCGSizeType, &sz as *const _ as *const c_void);

        let e1 = if !pos_val.is_null() {
            AXUIElementSetAttributeValue(win, pos_attr, pos_val as CFTypeRef)
        } else {
            -1
        };
        let e2 = if !sz_val.is_null() {
            AXUIElementSetAttributeValue(win, sz_attr, sz_val as CFTypeRef)
        } else {
            -1
        };
        // Second position pass: macOS clamps position against the old size before shrinking.
        if !pos_val.is_null() {
            let _ = AXUIElementSetAttributeValue(win, pos_attr, pos_val as CFTypeRef);
        }

        if !pos_val.is_null() {
            CFRelease(pos_val as CFTypeRef);
        }
        if !sz_val.is_null() {
            CFRelease(sz_val as CFTypeRef);
        }
        CFRelease(pos_attr);
        CFRelease(sz_attr);
        CFRelease(win as CFTypeRef);
        e1 == 0 || e2 == 0
    }
}
