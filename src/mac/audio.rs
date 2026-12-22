//! Desktop audio on macOS: system audio from ScreenCaptureKit (piggybacked on the
//! display capture stream so no second replayd stream is opened) -> Opus (48 kHz
//! stereo, 10 ms frames) -> opted-in clients with bounded per-client backpressure.

use super::ffi::*;
use crate::hub::{build_audio_packet, Hub, AUDIO_CHANNELS, AUDIO_RATE};
use parking_lot::Mutex;
use std::ffi::{c_int, c_void};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

#[link(name = "opus")]
extern "C" {
    fn opus_encoder_create(
        fs: i32,
        channels: c_int,
        application: c_int,
        error: *mut c_int,
    ) -> *mut c_void;
    fn opus_encoder_destroy(st: *mut c_void);
    fn opus_encoder_ctl(st: *mut c_void, request: c_int, ...) -> c_int;
    fn opus_encode(
        st: *mut c_void,
        pcm: *const i16,
        frame_size: c_int,
        data: *mut u8,
        max: i32,
    ) -> i32;
}

const OPUS_APPLICATION_RESTRICTED_LOWDELAY: c_int = 2051;
const OPUS_SET_BITRATE_REQUEST: c_int = 4002;
const OPUS_RESET_STATE_REQUEST: c_int = 4028;

/// 10 ms at 48 kHz stereo = 480 samples/channel = 960 interleaved i16 samples.
pub const FRAME: usize = 480;
const FRAME_SAMPLES: usize = FRAME * AUDIO_CHANNELS as usize;

struct Encoder {
    enc: *mut c_void,
    /// Interleaved stereo samples waiting for a whole 10 ms frame.
    pending: Vec<i16>,
    /// Reusable frame buffer (avoids per-frame heap allocation).
    frame: [i16; FRAME_SAMPLES],
    out: Vec<u8>,
}
unsafe impl Send for Encoder {}

impl Drop for Encoder {
    fn drop(&mut self) {
        if !self.enc.is_null() {
            unsafe { opus_encoder_destroy(self.enc) };
        }
    }
}

/// Converts a single normalized f32 sample to signed 16-bit PCM, mapping NaN/Inf to 0.
#[inline]
pub fn f32_to_i16(s: f32) -> i16 {
    if !s.is_finite() {
        return 0;
    }
    (s.clamp(-1.0, 1.0) * 32767.0) as i16
}

/// Appends stereo float samples as interleaved i16 into `pending`.
pub fn push_stereo_pcm(pending: &mut Vec<i16>, l: &[f32], r: &[f32]) {
    let n = l.len().min(r.len());
    pending.reserve(n * 2);
    for (&a, &b) in l[..n].iter().zip(&r[..n]) {
        pending.push(f32_to_i16(a));
        pending.push(f32_to_i16(b));
    }
}

/// Pops one interleaved 10 ms stereo frame from `pending` into `dst`.
/// Returns `None` if fewer than `FRAME_SAMPLES` are queued, `Some(true)` if non-silent,
/// or `Some(false)` if the frame is all-zero silence.
pub fn take_frame(pending: &mut Vec<i16>, dst: &mut [i16; FRAME_SAMPLES]) -> Option<bool> {
    if pending.len() < FRAME_SAMPLES {
        return None;
    }
    dst.copy_from_slice(&pending[..FRAME_SAMPLES]);
    pending.drain(..FRAME_SAMPLES);
    Some(dst.iter().any(|&s| s != 0))
}

impl Encoder {
    fn reset(&mut self) {
        self.pending.clear();
        if !self.enc.is_null() {
            unsafe { opus_encoder_ctl(self.enc, OPUS_RESET_STATE_REQUEST) };
        }
    }

    fn push(&mut self, hub: &Hub, l: &[f32], r: &[f32]) {
        push_stereo_pcm(&mut self.pending, l, r);
        while let Some(non_silent) = take_frame(&mut self.pending, &mut self.frame) {
            if !non_silent {
                continue;
            }
            let n = unsafe {
                opus_encode(
                    self.enc,
                    self.frame.as_ptr(),
                    FRAME as c_int,
                    self.out.as_mut_ptr(),
                    self.out.len() as i32,
                )
            };
            if n <= 0 {
                continue;
            }
            if let Some(pkt) = build_audio_packet(&self.out[..n as usize]) {
                hub.broadcast_audio(pkt);
            }
        }
    }
}

struct AudioSink {
    hub: Arc<Hub>,
    encoder: Mutex<Encoder>,
    active: AtomicBool,
}

static SINK: OnceLock<AudioSink> = OnceLock::new();

/// True once `spawn` initialized the macOS Opus audio sink.
pub fn is_enabled() -> bool {
    SINK.get().is_some()
}

/// Planar or interleaved float samples of one audio sample buffer as (left, right).
unsafe fn samples(sb: CMSampleBufferRef) -> Option<(Vec<f32>, Vec<f32>)> {
    let fmt = CMSampleBufferGetFormatDescription(sb);
    if fmt.is_null() {
        return None;
    }
    let asbd = CMAudioFormatDescriptionGetStreamBasicDescription(fmt).as_ref()?;
    if asbd.mFormatFlags & kAudioFormatFlagIsFloat == 0 || asbd.mBitsPerChannel != 32 {
        return None;
    }
    // Ask how big the buffer list must be, then fill one that size.
    let mut need = 0usize;
    CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
        sb,
        &mut need,
        std::ptr::null_mut(),
        0,
        std::ptr::null(),
        std::ptr::null(),
        kCMSampleBufferFlag_AudioBufferList_Assure16ByteAlignment,
        std::ptr::null_mut(),
    );
    if need == 0 || need > std::mem::size_of::<AudioBufferList8>() {
        return None;
    }
    let mut list: AudioBufferList8 = std::mem::zeroed();
    let mut block: CFTypeRef = std::ptr::null();
    let st = CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
        sb,
        std::ptr::null_mut(),
        &mut list,
        need,
        std::ptr::null(),
        std::ptr::null(),
        kCMSampleBufferFlag_AudioBufferList_Assure16ByteAlignment,
        &mut block,
    );
    if st != 0 {
        return None;
    }
    let buf = |i: usize| -> &[f32] {
        let b = list.mBuffers[i];
        if b.mData.is_null() || b.mDataByteSize < 4 {
            return &[];
        }
        std::slice::from_raw_parts(b.mData as *const f32, b.mDataByteSize as usize / 4)
    };
    let r = if list.mNumberBuffers >= 2 {
        Some((buf(0).to_vec(), buf(1).to_vec()))
    } else if list.mNumberBuffers == 1 {
        let ch = asbd.mChannelsPerFrame.max(1) as usize;
        let s = buf(0);
        let l: Vec<f32> = s.iter().step_by(ch).copied().collect();
        let r: Vec<f32> = if ch > 1 {
            s.iter().skip(1).step_by(ch).copied().collect()
        } else {
            l.clone()
        };
        Some((l, r))
    } else {
        None
    };
    if !block.is_null() {
        CFRelease(block);
    }
    r
}

/// Called from the ScreenCaptureKit audio dispatch queue for each audio sample buffer.
/// Does zero copying or encoding while no client has opted in (`au,1`).
pub fn on_sample_buffer(sb: CMSampleBufferRef) {
    let Some(sink) = SINK.get() else {
        return;
    };
    if !sink.hub.any_audio_client() {
        if sink.active.swap(false, Ordering::Relaxed) {
            sink.encoder.lock().reset();
            log::info!("audio streaming idle (no subscribers)");
        }
        return;
    }
    if !sink.active.swap(true, Ordering::Relaxed) {
        log::info!("audio streaming active");
    }
    if let Some((l, r)) = unsafe { samples(sb) } {
        if !l.is_empty() && !r.is_empty() {
            sink.encoder.lock().push(&sink.hub, &l, &r);
        }
    }
}

/// Initializes the macOS Opus audio sink so the display `Capturer` stream attaches
/// `SCStreamOutputType::Audio` and feeds system audio through it on demand.
pub fn spawn(_device: String, bitrate: i32, hub: Arc<Hub>) {
    let mut err = 0;
    let enc = unsafe {
        opus_encoder_create(
            AUDIO_RATE as i32,
            AUDIO_CHANNELS as c_int,
            OPUS_APPLICATION_RESTRICTED_LOWDELAY,
            &mut err,
        )
    };
    if enc.is_null() {
        log::error!("opus init failed: {err}; system audio disabled");
        return;
    }
    unsafe { opus_encoder_ctl(enc, OPUS_SET_BITRATE_REQUEST, bitrate as c_int) };
    let sink = AudioSink {
        hub,
        encoder: Mutex::new(Encoder {
            enc,
            pending: Vec::with_capacity(FRAME_SAMPLES * 2),
            frame: [0i16; FRAME_SAMPLES],
            out: vec![0u8; 4000],
        }),
        active: AtomicBool::new(false),
    };
    if SINK.set(sink).is_err() {
        log::warn!("audio sink already initialized");
        return;
    }
    log::info!(
        "system audio ready (Opus {} Hz, {} ch, {} bps; encodes on demand)",
        AUDIO_RATE,
        AUDIO_CHANNELS,
        bitrate
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn f32_to_i16_clamps_and_handles_non_finite() {
        assert_eq!(f32_to_i16(0.0), 0);
        assert_eq!(f32_to_i16(1.0), 32767);
        assert_eq!(f32_to_i16(-1.0), -32767);
        assert_eq!(f32_to_i16(2.5), 32767);
        assert_eq!(f32_to_i16(-2.5), -32767);
        assert_eq!(f32_to_i16(f32::NAN), 0);
        assert_eq!(f32_to_i16(f32::INFINITY), 0);
        assert_eq!(f32_to_i16(f32::NEG_INFINITY), 0);
    }

    #[test]
    fn push_and_take_frame_chunks_480_stereo_and_detects_silence() {
        let mut pending = Vec::new();
        let mut frame = [0i16; FRAME_SAMPLES];
        // Push 240 silent stereo samples -> not a full frame yet.
        let half_zero = vec![0.0f32; FRAME / 2];
        push_stereo_pcm(&mut pending, &half_zero, &half_zero);
        assert_eq!(take_frame(&mut pending, &mut frame), None);
        // Push 240 more -> full silent frame.
        push_stereo_pcm(&mut pending, &half_zero, &half_zero);
        assert_eq!(take_frame(&mut pending, &mut frame), Some(false));
        assert!(pending.is_empty());

        // Push 500 non-silent samples -> 1 full frame + 20 stereo samples leftover.
        let l = vec![0.5f32; FRAME + 20];
        let r = vec![-0.25f32; FRAME + 20];
        push_stereo_pcm(&mut pending, &l, &r);
        assert_eq!(take_frame(&mut pending, &mut frame), Some(true));
        assert_eq!(frame[0], f32_to_i16(0.5));
        assert_eq!(frame[1], f32_to_i16(-0.25));
        assert_eq!(pending.len(), 20 * 2);
        assert_eq!(take_frame(&mut pending, &mut frame), None);
    }
}
