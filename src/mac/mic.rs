//! Microphone sink on macOS. macOS has no built-in virtual microphone, so the client's
//! microphone is played into an output device that loops back to an input of the same
//! name, such as BlackHole (`brew install blackhole-2ch`); apps then record from that
//! input. The device's clock paces playback through an AudioQueue, which takes 20 ms
//! frames from the same jitter queue as the Linux FIFO writer. The AudioQueue is started
//! only while a client actively holds the mic and torn down cleanly on stop/disconnect.

use super::ffi::*;
use crate::mic::{next_frame, Queue, FRAME, RATE};
use parking_lot::Mutex;
use std::ffi::c_void;
use std::sync::{mpsc, Arc};

/// Names of loopback devices picked when --mic-device / --microphone-device isn't given.
const LOOPBACK: &[&str] = &[
    "BlackHole 2ch",
    "BlackHole 16ch",
    "BlackHole",
    "Loopback",
    "VB-Cable",
    "Soundflower",
];

/// Output devices as (name, UID).
fn output_devices() -> Vec<(String, String)> {
    let mut out = Vec::new();
    unsafe {
        let addr = AudioObjectPropertyAddress {
            mSelector: kAudioHardwarePropertyDevices,
            mScope: kAudioObjectPropertyScopeGlobal,
            mElement: kAudioObjectPropertyElementMain,
        };
        let mut size = 0u32;
        if AudioObjectGetPropertyDataSize(
            kAudioObjectSystemObject,
            &addr,
            0,
            std::ptr::null(),
            &mut size,
        ) != 0
        {
            return out;
        }
        let mut ids = vec![0u32; size as usize / 4];
        if AudioObjectGetPropertyData(
            kAudioObjectSystemObject,
            &addr,
            0,
            std::ptr::null(),
            &mut size,
            ids.as_mut_ptr() as *mut c_void,
        ) != 0
        {
            return out;
        }
        for id in ids {
            let streams = AudioObjectPropertyAddress {
                mSelector: kAudioDevicePropertyStreams,
                mScope: kAudioObjectPropertyScopeOutput,
                mElement: kAudioObjectPropertyElementMain,
            };
            let mut n = 0u32;
            if AudioObjectGetPropertyDataSize(id, &streams, 0, std::ptr::null(), &mut n) != 0
                || n == 0
            {
                continue;
            }
            let string = |sel: u32| {
                let a = AudioObjectPropertyAddress {
                    mSelector: sel,
                    mScope: kAudioObjectPropertyScopeGlobal,
                    mElement: kAudioObjectPropertyElementMain,
                };
                let mut s: CFStringRef = std::ptr::null();
                let mut size = std::mem::size_of::<CFStringRef>() as u32;
                if AudioObjectGetPropertyData(
                    id,
                    &a,
                    0,
                    std::ptr::null(),
                    &mut size,
                    &mut s as *mut _ as *mut c_void,
                ) != 0
                {
                    return String::new();
                }
                let r = cf_string(s);
                if !s.is_null() {
                    CFRelease(s);
                }
                r
            };
            out.push((
                string(kAudioObjectPropertyName),
                string(kAudioDevicePropertyDeviceUID),
            ));
        }
    }
    out
}

/// Pure device selector: exact match, prefix match, or first known virtual loopback device.
pub fn select_device<'a>(
    devs: &'a [(String, String)],
    name: Option<&str>,
) -> Option<(&'a str, &'a str)> {
    let pick = match name {
        Some(n) => devs
            .iter()
            .find(|(d, _)| d == n)
            .or_else(|| devs.iter().find(|(d, _)| d.starts_with(n))),
        None => LOOPBACK
            .iter()
            .find_map(|l| devs.iter().find(|(d, _)| d.contains(l))),
    };
    pick.map(|(d, uid)| (d.as_str(), uid.as_str()))
}

/// Returns `(name, UID)` of the output device to play the microphone into: the one named
/// (exactly or by prefix), else the first loopback device found. `None` turns the mic off
/// cleanly without failing server startup.
pub fn find_device(name: Option<&str>) -> Option<(String, String)> {
    let devs = output_devices();
    match select_device(&devs, name) {
        Some((d, uid)) => {
            log::info!("microphone: ready on \"{d}\"; apps record from its input");
            Some((d.to_string(), uid.to_string()))
        }
        None => {
            if name.is_some() {
                log::warn!(
                    "microphone off: no output device matching {:?}. Output devices: {}",
                    name,
                    devs.iter()
                        .map(|d| format!("\"{}\"", d.0))
                        .collect::<Vec<_>>()
                        .join(", ")
                );
            } else {
                log::info!(
                    "microphone off: no virtual loopback output device found (install e.g. `brew install blackhole-2ch`, or pass --mic-device)"
                );
            }
            None
        }
    }
}

struct Ctx {
    queue: Arc<Mutex<Queue>>,
    frame: Vec<i16>,
}

extern "C" fn refill(user: *mut c_void, aq: AudioQueueRef, buf: *mut AudioQueueBuffer) {
    unsafe {
        let (Some(ctx), Some(b)) = ((user as *mut Ctx).as_mut(), buf.as_mut()) else {
            return;
        };
        if b.mAudioData.is_null() || (b.mAudioDataBytesCapacity as usize) < FRAME * 2 {
            return;
        }
        next_frame(&ctx.queue, &mut ctx.frame);
        std::ptr::copy_nonoverlapping(ctx.frame.as_ptr(), b.mAudioData as *mut i16, FRAME);
        b.mAudioDataByteSize = (FRAME * 2) as u32;
        AudioQueueEnqueueBuffer(aq, buf, 0, std::ptr::null());
    }
}

struct ActiveOutput {
    aq: AudioQueueRef,
    ctx: *mut Ctx,
}

impl ActiveOutput {
    fn start(uid: &str, queue: Arc<Mutex<Queue>>) -> Option<Self> {
        let fmt = AudioStreamBasicDescription {
            mSampleRate: RATE as f64,
            mFormatID: kAudioFormatLinearPCM,
            mFormatFlags: kAudioFormatFlagIsSignedInteger | kAudioFormatFlagIsPacked,
            mBytesPerPacket: 2,
            mFramesPerPacket: 1,
            mBytesPerFrame: 2,
            mChannelsPerFrame: 1,
            mBitsPerChannel: 16,
            mReserved: 0,
        };
        let ctx = Box::into_raw(Box::new(Ctx {
            queue,
            frame: vec![0; FRAME],
        }));
        unsafe {
            let mut aq: AudioQueueRef = std::ptr::null_mut();
            let st = AudioQueueNewOutput(
                &fmt,
                refill,
                ctx as *mut c_void,
                std::ptr::null(),
                std::ptr::null(),
                0,
                &mut aq,
            );
            if st != 0 {
                log::error!("microphone: AudioQueueNewOutput failed ({st})");
                drop(Box::from_raw(ctx));
                return None;
            }
            let uid = objc2_core_foundation::CFString::from_str(uid);
            let uid_ref: CFStringRef = &*uid as *const _ as CFStringRef;
            let st = AudioQueueSetProperty(
                aq,
                kAudioQueueProperty_CurrentDevice,
                &uid_ref as *const _ as *const c_void,
                std::mem::size_of::<CFStringRef>() as u32,
            );
            if st != 0 {
                log::error!("microphone: cannot select the output device ({st})");
                AudioQueueDispose(aq, true);
                drop(Box::from_raw(ctx));
                return None;
            }
            // Three 20 ms buffers: 40-60 ms between the jitter queue and the device.
            for _ in 0..3 {
                let mut b: *mut AudioQueueBuffer = std::ptr::null_mut();
                if AudioQueueAllocateBuffer(aq, (FRAME * 2) as u32, &mut b) == 0 && !b.is_null() {
                    refill(ctx as *mut c_void, aq, b);
                }
            }
            let st = AudioQueueStart(aq, std::ptr::null());
            if st != 0 {
                log::error!("microphone: AudioQueueStart failed ({st})");
                AudioQueueDispose(aq, true);
                drop(Box::from_raw(ctx));
                return None;
            }
            Some(Self { aq, ctx })
        }
    }

    fn stop(self) {
        unsafe {
            let _ = AudioQueueStop(self.aq, true);
            // AudioQueueDispose(..., true) synchronously guarantees no further callbacks.
            let _ = AudioQueueDispose(self.aq, true);
            drop(Box::from_raw(self.ctx));
        }
    }
}

/// Starts the CoreAudio output stream into `uid` when `active_rx` receives `true`
/// and tears it down cleanly when `active_rx` receives `false` or disconnects.
pub fn play(uid: &str, queue: Arc<Mutex<Queue>>, active_rx: mpsc::Receiver<bool>) {
    let mut output: Option<ActiveOutput> = None;
    while let Ok(active) = active_rx.recv() {
        if active {
            if output.is_none() {
                output = ActiveOutput::start(uid, queue.clone());
            }
        } else if let Some(out) = output.take() {
            out.stop();
            queue.lock().clear();
        }
    }
    if let Some(out) = output.take() {
        out.stop();
        queue.lock().clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn select_device_prefers_exact_prefix_or_known_loopback() {
        let devs = vec![
            ("Mac mini Speakers".into(), "uid-speakers".into()),
            ("BlackHole 2ch".into(), "uid-bh2".into()),
            ("VB-Cable".into(), "uid-vbc".into()),
        ];
        assert_eq!(select_device(&devs, None), Some(("BlackHole 2ch", "uid-bh2")));
        assert_eq!(
            select_device(&devs, Some("VB-Cable")),
            Some(("VB-Cable", "uid-vbc"))
        );
        assert_eq!(
            select_device(&devs, Some("BlackHole")),
            Some(("BlackHole 2ch", "uid-bh2"))
        );
        assert_eq!(select_device(&devs, Some("Missing")), None);

        let builtin_only = vec![("Mac mini Speakers".into(), "uid-speakers".into())];
        assert_eq!(select_device(&builtin_only, None), None);
    }
}
