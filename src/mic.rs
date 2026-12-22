//! Microphone: Opus packets (or raw PCM) from a client -> a FIFO that PulseAudio reads
//! as the VM's microphone (module-pipe-source), or on macOS and Windows an audio
//! output device that loops back to an input (see `mac::mic`, `win::mic`). One client
//! holds the microphone at a time; a client that turns its microphone on takes it over.
//!
//! A writer thread feeds the FIFO a 20 ms frame on its own clock: the user's audio
//! when there is some, silence otherwise, so apps recording the microphone never
//! stall. A pipe source plays whatever arrives, so this clock (not PulseAudio's timer,
//! which runs slow at low latency on some VMs) sets the pace. Audio waits in a short
//! jitter queue that drops its oldest samples past MAX_QUEUED, so bursts after a
//! network stall or clock drift never become growing delay.

use crate::hub::{Hub, Out};
use bytes::Bytes;
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::ffi::{c_int, c_void};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::Instant;

/// Binary WebSocket frame tag for client -> server sequenced Opus mic packets:
/// `[0x03, seq_hi, seq_lo, ...opus_payload]`.
pub const MIC_FRAME_TAG: u8 = 0x03;
pub const MIC_CODEC: &str = "opus";
pub const MIC_CHANNELS: u8 = 1;

pub enum MicMsg {
    Start(u64),
    Opus(u64, Bytes),
    OpusSeq(u64, u16, Bytes),
    Pcm(u64, Bytes),
    Stop(u64),
}

// On Windows, build.rs links the static Opus from vcpkg (a #[link] would ask for a DLL).
#[cfg_attr(not(windows), link(name = "opus"))]
extern "C" {
    fn opus_decoder_create(fs: i32, channels: c_int, error: *mut c_int) -> *mut c_void;
    fn opus_decode(
        st: *mut c_void,
        data: *const u8,
        len: i32,
        pcm: *mut i16,
        frame_size: c_int,
        decode_fec: c_int,
    ) -> c_int;
}

pub const RATE: i32 = 48000;
/// 20 ms, the pace at which the sink takes audio.
pub const FRAME: usize = 960;
/// Start playing once 40 ms is buffered, absorbing network jitter.
pub const PREFILL: usize = 2 * FRAME;
/// At most 120 ms of audio waits to be played.
pub const MAX_QUEUED: usize = 6 * FRAME;

/// Encodes a client -> server mic Opus frame: `[0x03, seq_hi, seq_lo, ...payload]`.
#[cfg(test)]
pub fn encode_mic_frame(seq: u16, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(3 + payload.len());
    out.push(MIC_FRAME_TAG);
    out.extend_from_slice(&seq.to_be_bytes());
    out.extend_from_slice(payload);
    out
}

/// Decodes a client -> server mic Opus frame (`0x03` + 2-byte BE sequence + non-empty payload).
pub fn decode_mic_frame(frame: &[u8]) -> Option<(u16, &[u8])> {
    if frame.len() <= 3 || frame[0] != MIC_FRAME_TAG {
        return None;
    }
    let seq = u16::from_be_bytes([frame[1], frame[2]]);
    Some((seq, &frame[3..]))
}

/// Parses `mc,1`/`mc,0` (Voxl Pocket) or `mi,1`/`mi,0` (web client) text control commands.
pub fn parse_mic_command(cmd: &str, rest: &str) -> Option<bool> {
    if !matches!(cmd, "mc" | "mi") {
        return None;
    }
    match rest.trim() {
        "1" => Some(true),
        "0" => Some(false),
        _ => None,
    }
}

#[derive(Default)]
pub struct Queue {
    samples: VecDeque<i16>,
    playing: bool,
    dropped: usize,
    /// Times the jitter queue ran dry mid-stream (each one is an audible gap).
    underruns: usize,
}

impl Queue {
    /// Pushes decoded PCM samples, capping total buffered samples at `MAX_QUEUED`
    /// by dropping the oldest samples on overflow.
    pub fn push(&mut self, samples: &[i16]) {
        self.samples.extend(samples);
        let over = self.samples.len().saturating_sub(MAX_QUEUED);
        if over > 0 {
            self.samples.drain(..over);
            self.dropped += over;
        }
    }

    /// Reads the next frame into `frame`: queued audio once `PREFILL` has been
    /// reached, else silence. Records an underrun if the queue runs dry mid-stream.
    pub fn pop_frame(&mut self, frame: &mut [i16]) {
        if !self.playing && self.samples.len() >= PREFILL {
            self.playing = true;
        }
        frame.fill(0);
        if self.playing {
            let n = self.samples.len().min(frame.len());
            for (d, s) in frame.iter_mut().zip(self.samples.drain(..n)) {
                *d = s;
            }
            if n < frame.len() {
                self.playing = false; // ran dry: refill the jitter buffer first
                self.underruns += 1;
            }
        }
    }

    /// Drains all buffered samples and resets playback state, returning `(dropped, underruns)`.
    pub fn clear(&mut self) -> (usize, usize) {
        let stats = (self.dropped, self.underruns);
        *self = Queue::default();
        stats
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.samples.len()
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }

    #[cfg(test)]
    pub fn dropped(&self) -> usize {
        self.dropped
    }

    #[cfg(test)]
    pub fn underruns(&self) -> usize {
        self.underruns
    }
}

/// The next 20 ms to play: queued audio once the jitter buffer has filled, else silence.
pub fn next_frame(queue: &Mutex<Queue>, frame: &mut [i16]) {
    queue.lock().pop_frame(frame);
}

/// Opens the FIFO without blocking (fails until PulseAudio has it open for reading)
/// and shrinks its buffer, so audio that piles up while nobody records is at most
/// ~40 ms stale when someone starts.
#[cfg(target_os = "linux")]
fn open_fifo(path: &std::ffi::CStr) -> Option<std::os::fd::OwnedFd> {
    use nix::fcntl::{fcntl, open, FcntlArg, OFlag};
    use nix::sys::stat::Mode;
    let fd = open(
        path,
        OFlag::O_WRONLY | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .ok()?;
    let _ = fcntl(&fd, FcntlArg::F_SETPIPE_SZ(4096));
    Some(fd)
}

#[cfg(target_os = "linux")]
fn writer(path: std::ffi::CString, queue: Arc<Mutex<Queue>>) {
    use nix::errno::Errno;
    use nix::unistd::write;
    use std::time::Duration;
    let mut fd: Option<std::os::fd::OwnedFd> = None;
    let mut warned = false;
    let mut frame = vec![0i16; FRAME];
    let mut next = Instant::now();
    loop {
        next += Duration::from_millis(20);
        let now = Instant::now();
        if next > now {
            std::thread::sleep(next - now);
        } else if now - next > Duration::from_millis(200) {
            next = now; // fell behind (suspended?): don't try to catch up
        }
        next_frame(&queue, &mut frame);
        if fd.is_none() {
            fd = open_fifo(&path);
            match fd {
                Some(_) => {
                    log::info!("microphone: writing to {path:?}");
                    warned = false;
                }
                None if !warned => {
                    log::warn!(
                        "microphone: cannot open {path:?} (is PulseAudio's pipe source loaded?)"
                    );
                    warned = true;
                }
                None => {}
            }
        }
        if let Some(f) = &fd {
            let bytes =
                unsafe { std::slice::from_raw_parts(frame.as_ptr() as *const u8, FRAME * 2) };
            // EAGAIN: nobody is reading right now, so the frame isn't needed.
            if matches!(write(f, bytes), Err(e) if e != Errno::EAGAIN) {
                fd = None; // dropping the OwnedFd closes it
            }
        }
    }
}

/// `sink` is the FIFO's path on Linux and the output device's UID on macOS and Windows.
pub fn spawn(sink: String, hub: Arc<Hub>) -> mpsc::Sender<MicMsg> {
    let (tx, rx) = mpsc::channel::<MicMsg>();
    let queue = Arc::new(Mutex::new(Queue::default()));
    #[cfg(target_os = "macos")]
    let (active_tx, active_rx) = mpsc::channel::<bool>();
    {
        let queue = queue.clone();
        #[cfg(target_os = "linux")]
        let run = move || writer(std::ffi::CString::new(sink).unwrap(), queue);
        #[cfg(target_os = "macos")]
        let run = move || crate::mac::mic::play(&sink, queue, active_rx);
        #[cfg(windows)]
        let run = move || crate::win::mic::play(&sink, queue);
        std::thread::Builder::new()
            .name("mic-out".into())
            .spawn(run)
            .unwrap();
    }
    std::thread::Builder::new()
        .name("mic".into())
        .spawn(move || {
            let mut err = 0;
            let dec = unsafe { opus_decoder_create(RATE, 1, &mut err) };
            if dec.is_null() {
                log::error!("opus decoder init failed: {err}");
                return;
            }
            let mut owner: Option<u64> = None;
            let mut last_seq: Option<u16> = None;
            let mut since = Instant::now();
            let mut pcm = vec![0i16; 5760];
            let tell = |id: u64, on: bool| {
                if let Some(c) = hub.clients.lock().iter().find(|c| c.id == id) {
                    c.send(Out::Text(format!("{{\"t\":\"mic\",\"on\":{on}}}")));
                }
            };
            let push = |samples: &[i16]| {
                queue.lock().push(samples);
            };
            let reset = || queue.lock().clear();
            while let Ok(m) = rx.recv() {
                match m {
                    MicMsg::Start(id) => {
                        let was_idle = owner.is_none();
                        if let Some(prev) = owner.filter(|&p| p != id) {
                            tell(prev, false);
                        }
                        reset();
                        owner = Some(id);
                        last_seq = None;
                        since = Instant::now();
                        #[cfg(target_os = "macos")]
                        if was_idle {
                            let _ = active_tx.send(true);
                        }
                        #[cfg(not(target_os = "macos"))]
                        let _ = was_idle;
                        tell(id, true);
                        log::info!("microphone on (client {id})");
                    }
                    MicMsg::Opus(id, b) if owner == Some(id) => {
                        let n = unsafe {
                            opus_decode(
                                dec,
                                b.as_ptr(),
                                b.len() as i32,
                                pcm.as_mut_ptr(),
                                pcm.len() as c_int,
                                0,
                            )
                        };
                        if n > 0 {
                            push(&pcm[..n as usize]);
                        }
                    }
                    MicMsg::OpusSeq(id, seq, b) if owner == Some(id) => {
                        if let Some(prev) = last_seq {
                            let delta = seq.wrapping_sub(prev);
                            if delta == 0 || delta > 32768 {
                                // Duplicate or out-of-order stale packet: drop cleanly.
                                continue;
                            }
                        }
                        last_seq = Some(seq);
                        let n = unsafe {
                            opus_decode(
                                dec,
                                b.as_ptr(),
                                b.len() as i32,
                                pcm.as_mut_ptr(),
                                pcm.len() as c_int,
                                0,
                            )
                        };
                        if n > 0 {
                            push(&pcm[..n as usize]);
                        }
                    }
                    MicMsg::Pcm(id, b) if owner == Some(id) => {
                        let n = (b.len() / 2).min(pcm.len());
                        for (i, d) in pcm[..n].iter_mut().enumerate() {
                            *d = i16::from_le_bytes([b[2 * i], b[2 * i + 1]]);
                        }
                        push(&pcm[..n]);
                    }
                    MicMsg::Stop(id) if owner == Some(id) => {
                        owner = None;
                        last_seq = None;
                        let (dropped, underruns) = reset();
                        #[cfg(target_os = "macos")]
                        let _ = active_tx.send(false);
                        tell(id, false);
                        log::info!(
                            "microphone off (client {id}, {:.1} s, {} ms dropped, {underruns} underruns)",
                            since.elapsed().as_secs_f64(),
                            dropped * 1000 / RATE as usize
                        );
                    }
                    _ => {}
                }
            }
        })
        .unwrap();
    tx
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mic_frame_encode_decode_roundtrip_and_wrap() {
        for seq in [0u16, 1, 0x1234, u16::MAX] {
            let payload = [0xde, 0xad, 0xbe, 0xef];
            let frame = encode_mic_frame(seq, &payload);
            assert_eq!(frame[0], MIC_FRAME_TAG);
            assert_eq!(&frame[1..3], &seq.to_be_bytes());
            let (decoded_seq, decoded_payload) = decode_mic_frame(&frame).expect("valid frame");
            assert_eq!(decoded_seq, seq);
            assert_eq!(decoded_payload, &payload);
        }
        assert!(decode_mic_frame(&[]).is_none());
        assert!(decode_mic_frame(&[MIC_FRAME_TAG, 0, 1]).is_none(), "empty payload rejected");
        assert!(decode_mic_frame(&[0x02, 0, 1, 0xaa]).is_none(), "wrong tag rejected");
    }

    #[test]
    fn mic_command_parsing() {
        assert_eq!(parse_mic_command("mc", "1"), Some(true));
        assert_eq!(parse_mic_command("mc", "0"), Some(false));
        assert_eq!(parse_mic_command("mi", "1"), Some(true));
        assert_eq!(parse_mic_command("mi", "0"), Some(false));
        assert_eq!(parse_mic_command("mc", "2"), None);
        assert_eq!(parse_mic_command("au", "1"), None);
    }

    #[test]
    fn queue_prefill_playback_underrun_and_clear() {
        let mut q = Queue::default();
        let mut out = vec![99i16; FRAME];

        // Below PREFILL (2 * FRAME): outputs silence.
        q.push(&vec![7i16; FRAME]);
        q.pop_frame(&mut out);
        assert!(out.iter().all(|&s| s == 0));
        assert_eq!(q.underruns(), 0);
        assert_eq!(q.len(), FRAME);

        // Reaching PREFILL starts playback.
        q.push(&vec![11i16; FRAME]);
        q.pop_frame(&mut out);
        assert!(out.iter().all(|&s| s == 7));
        q.pop_frame(&mut out);
        assert!(out.iter().all(|&s| s == 11));
        assert_eq!(q.underruns(), 0);

        // Running dry mid-stream records an underrun and outputs silence.
        q.pop_frame(&mut out);
        assert!(out.iter().all(|&s| s == 0));
        assert_eq!(q.underruns(), 1);

        // Clear resets queue and returns stats.
        q.push(&vec![5i16; FRAME]);
        let (dropped, underruns) = q.clear();
        assert_eq!(dropped, 0);
        assert_eq!(underruns, 1);
        assert!(q.is_empty());
    }

    #[test]
    fn queue_overflow_drops_oldest_samples() {
        let mut q = Queue::default();
        // Push 8 frames (MAX_QUEUED is 6 frames); frames 0 and 1 should be dropped.
        for i in 0..8i16 {
            q.push(&vec![i + 1; FRAME]);
        }
        assert_eq!(q.len(), MAX_QUEUED);
        assert_eq!(q.dropped(), 2 * FRAME);

        let mut out = vec![0i16; FRAME];
        q.pop_frame(&mut out);
        assert!(out.iter().all(|&s| s == 3), "oldest 2 frames were dropped");
    }
}
