//! Dynamic resolution on Windows: switches the captured display to the mode that best
//! fits the viewer's window. Displays only offer fixed modes (a VM's virtual display
//! offers many), so the desktop takes the largest one that fits rather than the exact
//! size. Changes are temporary (CDS_FULLSCREEN): Windows restores the user's mode
//! when voxl exits, even on a crash.

use parking_lot::Mutex;
use std::time::{Duration, Instant};
use windows::core::PCWSTR;
use windows::Win32::Graphics::Gdi::{
    ChangeDisplaySettingsExW, EnumDisplaySettingsW, CDS_FULLSCREEN, DEVMODEW,
    DISP_CHANGE_SUCCESSFUL, DM_BITSPERPEL, DM_DISPLAYFREQUENCY, DM_PELSHEIGHT, DM_PELSWIDTH,
    ENUM_CURRENT_SETTINGS, ENUM_DISPLAY_SETTINGS_MODE,
};

/// Smallest desktop a client may ask for.
pub const MIN: (u32, u32) = (640, 480);

/// Most pixels a mode may have to be offered (x264's cost grows with area), unless it
/// is the current one.
const MAX_PIXELS: u64 = 2560 * 1600;

/// Sizes of the selectable modes, for `fit`.
static SIZES: Mutex<Vec<(u32, u32)>> = Mutex::new(Vec::new());

/// Picks the best supported mode for a request of `w`x`h` pixels: an exact match if
/// supported, otherwise the largest mode that fits within `w`x`h`, or the smallest
/// supported mode if none fits, or `max` if no modes are available.
pub(crate) fn pick_mode(sizes: &[(u32, u32)], w: u32, h: u32, max: (u32, u32)) -> (u32, u32) {
    if sizes.contains(&(w, h)) {
        return (w, h);
    }
    let area = |s: &&(u32, u32)| s.0 as u64 * s.1 as u64;
    sizes
        .iter()
        .filter(|s| s.0 <= w && s.1 <= h)
        .max_by_key(area)
        .or_else(|| sizes.iter().min_by_key(area))
        .copied()
        .unwrap_or(max)
}

/// The size the desktop would take for a request of `w`x`h` pixels: the largest
/// mode that fits, or the smallest mode if none does.
pub fn fit(w: u32, h: u32, max: (u32, u32)) -> (u32, u32) {
    pick_mode(&SIZES.lock(), w, h, max)
}

pub struct Screen {
    device: Vec<u16>,
    modes: Vec<DEVMODEW>,
    max: (u32, u32),
    current: (u32, u32),
}

unsafe impl Send for Screen {}

fn mode(device: &[u16], i: ENUM_DISPLAY_SETTINGS_MODE) -> Option<DEVMODEW> {
    let mut m = DEVMODEW {
        dmSize: std::mem::size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    unsafe { EnumDisplaySettingsW(PCWSTR(device.as_ptr()), i, &mut m) }
        .as_bool()
        .then_some(m)
}

fn size(m: &DEVMODEW) -> (u32, u32) {
    (m.dmPelsWidth, m.dmPelsHeight)
}

/// Current size of the display.
fn current(device: &[u16]) -> Option<(u32, u32)> {
    mode(device, ENUM_CURRENT_SETTINGS).map(|m| size(&m))
}

struct EnumeratedModes {
    modes: Vec<DEVMODEW>,
    max: (u32, u32),
    current: (u32, u32),
}

fn enumerate_modes(device: &[u16]) -> Result<EnumeratedModes, String> {
    let cur = mode(device, ENUM_CURRENT_SETTINGS).ok_or("no current display mode")?;
    let mut modes: Vec<DEVMODEW> = Vec::new();
    let mut i = 0;
    while let Some(m) = mode(device, ENUM_DISPLAY_SETTINGS_MODE(i)) {
        i += 1;
        let s = size(&m);
        // Same colour depth and refresh as now, one entry per size.
        if m.dmBitsPerPel != cur.dmBitsPerPel
            || m.dmDisplayFrequency != cur.dmDisplayFrequency
            || s.0 < MIN.0
            || s.1 < MIN.1
            || s.0 % 2 != 0
            || s.1 % 2 != 0
            || (s.0 as u64 * s.1 as u64 > MAX_PIXELS && s != size(&cur))
            || modes.iter().any(|x| size(x) == s)
        {
            continue;
        }
        modes.push(m);
    }
    modes.sort_by_key(|m| m.dmPelsWidth as u64 * m.dmPelsHeight as u64);
    let current = size(&cur);
    let max = modes.last().map(size).unwrap_or(current);
    Ok(EnumeratedModes {
        modes,
        max,
        current,
    })
}

impl Screen {
    pub fn open(_display: Option<&str>) -> Result<Self, String> {
        let out = super::output().ok_or("no display")?;
        let device = out.device_name();
        let enumerated = enumerate_modes(&device)?;
        if enumerated.modes.len() < 2 {
            return Err("the display offers no other modes".into());
        }
        *SIZES.lock() = enumerated.modes.iter().map(size).collect();
        log::info!(
            "display modes: {}",
            enumerated
                .modes
                .iter()
                .map(|m| format!("{}x{}", m.dmPelsWidth, m.dmPelsHeight))
                .collect::<Vec<_>>()
                .join(", ")
        );
        Ok(Screen {
            current: enumerated.current,
            device,
            modes: enumerated.modes,
            max: enumerated.max,
        })
    }

    /// Re-queries the active DXGI output and its supported modes, recovering if a
    /// display hotplug or driver reset renumbered `\\.\DISPLAYn`.
    fn refresh(&mut self) -> Result<(), String> {
        let out = super::output().ok_or("no display")?;
        let device = out.device_name();
        let enumerated = enumerate_modes(&device)?;
        *SIZES.lock() = enumerated.modes.iter().map(size).collect();
        self.device = device;
        self.modes = enumerated.modes;
        self.max = enumerated.max;
        self.current = enumerated.current;
        log::info!(
            "refreshed display modes ({} modes, current {}x{})",
            self.modes.len(),
            self.current.0,
            self.current.1
        );
        Ok(())
    }

    pub fn max(&self) -> (u32, u32) {
        self.max
    }

    pub fn fit(&self, w: u32, h: u32) -> (u32, u32) {
        fit(w, h, self.max)
    }

    /// Applies a display mode matching `w`x`h`. Returns `Ok(true)` if the display mode
    /// changed, `Ok(false)` if already at the target mode (or no matching mode exists),
    /// and `Err` if `ChangeDisplaySettingsExW` failed.
    pub fn resize(&mut self, w: u32, h: u32) -> Result<bool, String> {
        let active_device = super::output().map(|o| o.device_name());
        if current(&self.device).is_none()
            || active_device.as_deref() != Some(self.device.as_slice())
        {
            self.refresh()?;
        }
        let want = self.fit(w, h);
        if let Some(c) = current(&self.device) {
            self.current = c;
        }
        if want == self.current {
            return Ok(false);
        }
        let Some(mut m) = self.modes.iter().find(|m| size(m) == want).copied() else {
            return Ok(false);
        };
        m.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT | DM_BITSPERPEL | DM_DISPLAYFREQUENCY;
        let r = unsafe {
            ChangeDisplaySettingsExW(
                PCWSTR(self.device.as_ptr()),
                Some(&m),
                None,
                CDS_FULLSCREEN,
                None,
            )
        };
        if r != DISP_CHANGE_SUCCESSFUL {
            return Err(format!("ChangeDisplaySettingsEx: {}", r.0));
        }
        // Capture restarts right after; let the new size settle first.
        let t = Instant::now();
        while t.elapsed() < Duration::from_secs(2) && current(&self.device) != Some(want) {
            std::thread::sleep(Duration::from_millis(20));
        }
        self.current = want;
        log::info!("display set to {}x{}", want.0, want.1);
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pick_mode_prefers_exact_match() {
        let modes = [(1280, 720), (1200, 1200), (1600, 900), (1920, 1080)];
        assert_eq!(pick_mode(&modes, 1600, 900, (1920, 1080)), (1600, 900));
        assert_eq!(pick_mode(&modes, 1200, 1200, (1920, 1080)), (1200, 1200));
    }

    #[test]
    fn pick_mode_selects_largest_fitting_mode() {
        let modes = [(800, 600), (1280, 720), (1600, 900), (1920, 1080)];
        assert_eq!(pick_mode(&modes, 1700, 1000, (1920, 1080)), (1600, 900));
        assert_eq!(pick_mode(&modes, 1599, 900, (1920, 1080)), (1280, 720));
    }

    #[test]
    fn pick_mode_falls_back_to_smallest_or_max() {
        let modes = [(800, 600), (1280, 720), (1920, 1080)];
        assert_eq!(pick_mode(&modes, 640, 480, (1920, 1080)), (800, 600));
        assert_eq!(pick_mode(&[], 1600, 900, (1920, 1080)), (1920, 1080));
    }
}
