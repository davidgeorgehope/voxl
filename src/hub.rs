//! Shared state between media producers (video/audio/cursor/clipboard) and websocket clients.

use bytes::Bytes;
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::mpsc;

/// Binary frame tag for server -> client Opus audio packets (does not collide with
/// 0x01 video, 0x03 cursor, or 0x04 clipboard image).
pub const AUDIO_TAG: u8 = 0x02;
pub const AUDIO_RATE: u32 = 48000;
pub const AUDIO_CHANNELS: u16 = 2;
pub const AUDIO_CODEC: &str = "opus";
/// Max queued audio packets per client (~100 ms at 10 ms/packet) before dropping so
/// slow audio clients never stall video or grow the outbound queue unboundedly.
pub const MAX_AUDIO_QUEUED: usize = 10;

/// Frames an encoded Opus payload with the 1-byte audio tag (`0x02`).
pub fn build_audio_packet(payload: &[u8]) -> Option<Bytes> {
    if payload.is_empty() {
        return None;
    }
    let mut m = Vec::with_capacity(payload.len() + 1);
    m.push(AUDIO_TAG);
    m.extend_from_slice(payload);
    Some(Bytes::from(m))
}

pub enum Out {
    Bin(Bytes),
    /// Bounded-backpressure audio frame; decrements `Client::audio_queued` when sent.
    Audio(Bytes),
    Text(String),
}

/// Video codec a client receives. Every client gets H.264 unless it asks for HEVC
/// (`cd,<codec>,...`) and this server can encode it in hardware.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum Codec {
    H264 = 0,
    Hevc = 1,
    /// HEVC Main 4:4:4: full-resolution color.
    Hevc444 = 2,
}

impl Codec {
    pub const ALL: [Codec; 3] = [Codec::H264, Codec::Hevc, Codec::Hevc444];
    pub fn name(self) -> &'static str {
        match self {
            Codec::H264 => "h264",
            Codec::Hevc => "hevc",
            Codec::Hevc444 => "hevc444",
        }
    }
    pub fn parse(s: &str) -> Option<Codec> {
        Codec::ALL.into_iter().find(|c| c.name() == s)
    }
    pub fn from_u8(v: u8) -> Codec {
        match v {
            1 => Codec::Hevc,
            2 => Codec::Hevc444,
            _ => Codec::H264,
        }
    }
    pub fn bit(self) -> u8 {
        1 << self as u8
    }
}

pub struct Inflight {
    pub id: u32,
    pub sent: Instant,
    pub bytes: usize,
}

pub struct Client {
    pub id: u64,
    pub tx: mpsc::UnboundedSender<Out>,
    pub video: AtomicBool,
    pub audio: AtomicBool,
    pub audio_queued: AtomicUsize,
    pub inflight: Mutex<VecDeque<Inflight>>,
    /// Smoothed min RTT (ms), from pings.
    pub min_rtt_ms: AtomicU32,
    /// Exponentially-weighted estimate of delivered bytes/sec, from acks.
    pub delivered: Mutex<RateEst>,
    pub needs_keyframe: AtomicBool,
    /// Has received a keyframe since (re)starting video.
    pub started: AtomicBool,
    pub delay: Mutex<DelayEst>,
    /// `Codec` as u8.
    pub codec: AtomicU8,
    /// True while this client receives a dedicated single-window stream (`--window-mode`),
    /// excluding it from the shared desktop broadcast.
    pub window_mode: AtomicBool,
    /// Pointer/scroll coordinate mapping while in single-window mode.
    pub window_mapping: Mutex<Option<crate::window_mode::WindowMapping>>,
}

/// Send->ack delay tracking: `base` is the (slowly expiring) minimum, the excess over
/// it is queueing somewhere on the path (network buffers or a slow decoder).
pub struct DelayEst {
    pub base_ms: f64,
    pub base_at: Instant,
    pub queue_ms: f64,
}

pub struct RateEst {
    pub window_start: Instant,
    pub bytes: usize,
    pub rate_bps: f64,
}

impl Client {
    pub fn codec(&self) -> Codec {
        Codec::from_u8(self.codec.load(Ordering::Relaxed))
    }

    pub fn send(&self, m: Out) {
        let _ = self.tx.send(m);
    }

    /// Enqueues an audio frame if the client opted in and has fewer than
    /// `MAX_AUDIO_QUEUED` audio packets pending. Returns `true` if queued.
    pub fn send_audio(&self, payload: Bytes) -> bool {
        if !self.audio.load(Ordering::Relaxed) {
            return false;
        }
        let mut cur = self.audio_queued.load(Ordering::Relaxed);
        let reserved = loop {
            if cur >= MAX_AUDIO_QUEUED {
                break false;
            }
            match self.audio_queued.compare_exchange_weak(
                cur,
                cur + 1,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break true,
                Err(next) => cur = next,
            }
        };
        if !reserved {
            return false;
        }
        if self.tx.send(Out::Audio(payload)).is_err() {
            self.on_audio_dequeued();
            return false;
        }
        true
    }

    pub fn on_audio_dequeued(&self) {
        let mut cur = self.audio_queued.load(Ordering::Relaxed);
        while cur > 0 {
            match self.audio_queued.compare_exchange_weak(
                cur,
                cur - 1,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(next) => cur = next,
            }
        }
    }

    pub fn on_ack(&self, id: u32) {
        let mut q = self.inflight.lock();
        let mut acked = 0;
        let mut sample = None;
        while let Some(f) = q.front() {
            if wrapping_le(f.id, id) {
                acked += f.bytes;
                if f.id == id {
                    sample = Some(f.sent.elapsed().as_secs_f64() * 1000.0);
                }
                q.pop_front();
            } else {
                break;
            }
        }
        drop(q);
        if let Some(ms) = sample {
            let mut e = self.delay.lock();
            if ms < e.base_ms || e.base_at.elapsed().as_secs() >= 10 {
                e.base_ms = ms;
                e.base_at = Instant::now();
            }
            let qd = ms - e.base_ms;
            e.queue_ms = e.queue_ms * 0.7 + qd * 0.3;
        }
        let mut d = self.delivered.lock();
        d.bytes += acked;
        let el = d.window_start.elapsed().as_secs_f64();
        if el >= 0.5 {
            let r = d.bytes as f64 * 8.0 / el;
            d.rate_bps = if d.rate_bps == 0.0 {
                r
            } else {
                d.rate_bps * 0.6 + r * 0.4
            };
            d.bytes = 0;
            d.window_start = Instant::now();
        }
    }

    /// Frames in flight and age of the oldest unacknowledged one.
    pub fn backlog(&self) -> (usize, u128) {
        let q = self.inflight.lock();
        (
            q.len(),
            q.front().map(|f| f.sent.elapsed().as_millis()).unwrap_or(0),
        )
    }
}

/// A non-blocking, close-on-exec pipe for waking a thread that polls file descriptors
/// (`pipe2` with those flags, which macOS lacks).
#[cfg(unix)]
pub fn wake_pipe() -> nix::Result<(std::os::fd::OwnedFd, std::os::fd::OwnedFd)> {
    use nix::fcntl::{fcntl, FcntlArg, FdFlag, OFlag};
    let (r, w) = nix::unistd::pipe()?;
    for fd in [&r, &w] {
        fcntl(fd, FcntlArg::F_SETFL(OFlag::O_NONBLOCK))?;
        fcntl(fd, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC))?;
    }
    Ok((r, w))
}

/// Something `wait_any` can wait for: a file descriptor on Unix, a handle on Windows.
#[cfg(unix)]
pub type Waitable<'a> = std::os::fd::BorrowedFd<'a>;
#[cfg(windows)]
pub type Waitable<'a> = std::os::windows::io::BorrowedHandle<'a>;

/// Wakes a thread blocked in `wait_any`: a pipe on Unix, an event on Windows.
pub struct Wake {
    #[cfg(unix)]
    r: std::os::fd::OwnedFd,
    #[cfg(unix)]
    w: std::os::fd::OwnedFd,
    #[cfg(windows)]
    event: std::os::windows::io::OwnedHandle,
}

impl Wake {
    #[cfg(unix)]
    pub fn new() -> std::io::Result<Self> {
        let (r, w) = wake_pipe()?;
        Ok(Wake { r, w })
    }

    #[cfg(windows)]
    pub fn new() -> std::io::Result<Self> {
        use std::os::windows::io::FromRawHandle;
        // Manual reset: signalled until drained, however many wakes came in between.
        let h = unsafe { windows::Win32::System::Threading::CreateEventW(None, true, false, None) }
            .map_err(std::io::Error::other)?;
        Ok(Wake {
            event: unsafe { std::os::windows::io::OwnedHandle::from_raw_handle(h.0) },
        })
    }

    pub fn signal(&self) {
        #[cfg(unix)]
        let _ = nix::unistd::write(&self.w, &[1u8]);
        #[cfg(windows)]
        unsafe {
            use std::os::windows::io::AsRawHandle;
            let _ = windows::Win32::System::Threading::SetEvent(
                windows::Win32::Foundation::HANDLE(self.event.as_raw_handle()),
            );
        }
    }

    pub fn drain(&self) {
        #[cfg(unix)]
        {
            let mut buf = [0u8; 64];
            while matches!(nix::unistd::read(&self.r, &mut buf), Ok(n) if n > 0) {}
        }
        #[cfg(windows)]
        unsafe {
            use std::os::windows::io::AsRawHandle;
            let _ = windows::Win32::System::Threading::ResetEvent(
                windows::Win32::Foundation::HANDLE(self.event.as_raw_handle()),
            );
        }
    }

    pub fn waitable(&self) -> Waitable<'_> {
        #[cfg(unix)]
        return std::os::fd::AsFd::as_fd(&self.r);
        #[cfg(windows)]
        return std::os::windows::io::AsHandle::as_handle(&self.event);
    }
}

/// Blocks until one of `w` is ready or `timeout_ms` passes (negative: no timeout).
pub fn wait_any(w: &[Waitable], timeout_ms: i32) {
    #[cfg(unix)]
    {
        use nix::poll::{poll, PollFd, PollFlags, PollTimeout};
        let mut p: Vec<PollFd> = w
            .iter()
            .map(|&fd| PollFd::new(fd, PollFlags::POLLIN))
            .collect();
        let _ = poll(
            &mut p,
            PollTimeout::try_from(timeout_ms).unwrap_or(PollTimeout::NONE),
        );
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::Foundation::HANDLE;
        let hs: Vec<HANDLE> = w.iter().map(|h| HANDLE(h.as_raw_handle())).collect();
        let ms = if timeout_ms < 0 {
            windows::Win32::System::Threading::INFINITE
        } else {
            timeout_ms as u32
        };
        unsafe { windows::Win32::System::Threading::WaitForMultipleObjects(&hs, false, ms) };
    }
}

fn wrapping_le(a: u32, b: u32) -> bool {
    b.wrapping_sub(a) < 0x8000_0000
}

#[derive(Default)]
pub struct Stats {
    pub captured: AtomicU64,
    pub encoded: AtomicU64,
    pub bytes: AtomicU64,
    pub encode_us: AtomicU64,
    pub grab_us: AtomicU64,
    pub convert_us: AtomicU64,
    pub flow_blocked: AtomicU64,
    pub paintovers: AtomicU64,
    pub keyframes: AtomicU64,
    pub refines: AtomicU64,
    pub damage_wait_us: AtomicU64,
    pub send_lat_us: AtomicU64,
}

pub struct Hub {
    pub clients: Mutex<Vec<Arc<Client>>>,
    pub next_id: AtomicU64,
    pub stats: Stats,
    pub width: AtomicU32,
    pub height: AtomicU32,
    /// Encoded stripes as (y, height).
    pub stripes: Mutex<Vec<(u32, u32)>>,
    /// Adaptive bitrate cap applied by the encoder (kbit/s).
    pub target_kbps: AtomicU32,
    /// Last cursor message, replayed to new clients.
    pub cursor: Mutex<Option<Bytes>>,
    /// Wakes the capture thread (acks, joins, keyframe requests).
    pub waker: Wake,
    pub input: Mutex<Option<std::sync::mpsc::Sender<crate::input::InputEvent>>>,
    pub last_clipboard: Mutex<Option<String>>,
    /// Desktop size a client asked for (dynamic resolution), applied by the video thread.
    pub resize_req: Mutex<Option<(u32, u32)>>,
    /// Largest desktop size (Some when dynamic resolution is on).
    pub resize_max: Mutex<Option<(u32, u32)>>,
    /// Server settings sent in every `hello` besides the geometry (audio, files, ...).
    pub hello_extra: Mutex<serde_json::Map<String, serde_json::Value>>,
    /// Screenshot requests, answered by the capture thread with the current screen.
    pub snapshots: Mutex<Vec<tokio::sync::oneshot::Sender<Arc<crate::record::Snapshot>>>>,
    /// When each part of the screen last changed (`/wait`).
    pub activity: crate::wait::Activity,
    /// Codecs clients may ask for (H.264 always; HEVC with a hardware encoder).
    pub codecs: Mutex<Vec<Codec>>,
    /// Clients may ask for a virtual display sized to them (macOS).
    pub vd_enabled: AtomicBool,
    /// The virtual display asked for: (client, width, height, HiDPI).
    pub vd_req: Mutex<Option<(u64, u32, u32, bool)>>,
    /// `vd_req` changed; the video thread applies it.
    pub vd_dirty: AtomicBool,
    /// `--window-mode` enabled (macOS, default off).
    pub window_mode_enabled: AtomicBool,
    /// VideoConfig cloned for per-client window streams.
    pub window_video_cfg: Mutex<Option<crate::video::VideoConfig>>,
}

impl Hub {
    pub fn new() -> Arc<Self> {
        Arc::new(Hub {
            clients: Mutex::new(Vec::new()),
            next_id: AtomicU64::new(1),
            stats: Stats::default(),
            width: AtomicU32::new(0),
            height: AtomicU32::new(0),
            target_kbps: AtomicU32::new(0),
            stripes: Mutex::new(Vec::new()),
            cursor: Mutex::new(None),
            waker: Wake::new().expect("wake"),
            input: Mutex::new(None),
            last_clipboard: Mutex::new(None),
            resize_req: Mutex::new(None),
            resize_max: Mutex::new(None),
            hello_extra: Mutex::new(serde_json::Map::new()),
            snapshots: Mutex::new(Vec::new()),
            activity: Default::default(),
            codecs: Mutex::new(vec![Codec::H264]),
            vd_enabled: AtomicBool::new(false),
            vd_req: Mutex::new(None),
            vd_dirty: AtomicBool::new(false),
            window_mode_enabled: AtomicBool::new(false),
            window_video_cfg: Mutex::new(None),
        })
    }

    pub fn wake(&self) {
        self.waker.signal();
    }

    pub fn drain_wake(&self) {
        self.waker.drain();
    }

    pub fn add_client(&self, tx: mpsc::UnboundedSender<Out>) -> Arc<Client> {
        let c = Arc::new(Client {
            id: self.next_id.fetch_add(1, Ordering::Relaxed),
            tx,
            video: AtomicBool::new(false),
            audio: AtomicBool::new(false),
            audio_queued: AtomicUsize::new(0),
            inflight: Mutex::new(VecDeque::new()),
            min_rtt_ms: AtomicU32::new(0),
            delivered: Mutex::new(RateEst {
                window_start: Instant::now(),
                bytes: 0,
                rate_bps: 0.0,
            }),
            needs_keyframe: AtomicBool::new(true),
            started: AtomicBool::new(false),
            delay: Mutex::new(DelayEst {
                base_ms: f64::MAX,
                base_at: Instant::now(),
                queue_ms: 0.0,
            }),
            codec: AtomicU8::new(Codec::H264 as u8),
            window_mode: AtomicBool::new(false),
            window_mapping: Mutex::new(None),
        });
        self.clients.lock().push(c.clone());
        c
    }

    pub fn remove_client(&self, id: u64) {
        self.clients.lock().retain(|c| c.id != id);
        // Its virtual display goes with it.
        let mut vd = self.vd_req.lock();
        if vd.is_some_and(|v| v.0 == id) {
            *vd = None;
            self.vd_dirty.store(true, Ordering::Relaxed);
        }
        drop(vd);
        self.wake();
    }

    pub fn video_clients(&self) -> Vec<Arc<Client>> {
        self.clients
            .lock()
            .iter()
            .filter(|c| c.video.load(Ordering::Relaxed) && !c.window_mode.load(Ordering::Relaxed))
            .cloned()
            .collect()
    }

    /// The `hello` message: current geometry plus the server's settings.
    pub fn hello(&self) -> String {
        let mut m = self.hello_extra.lock().clone();
        m.insert("t".into(), "hello".into());
        m.insert("w".into(), self.width.load(Ordering::Relaxed).into());
        m.insert("h".into(), self.height.load(Ordering::Relaxed).into());
        m.insert("stripes".into(), serde_json::json!(*self.stripes.lock()));
        let codecs: Vec<&str> = self.codecs.lock().iter().map(|c| c.name()).collect();
        m.insert("codecs".into(), serde_json::json!(codecs));
        #[cfg(target_os = "macos")]
        if crate::mac::stream::waiting_for_capture() {
            m.insert(
                "capture".into(),
                "waiting for screen-recording approval".into(),
            );
        }
        serde_json::Value::Object(m).to_string()
    }

    /// After the stream restarts (new size): every client needs the new geometry and
    /// a keyframe, and acks for the old stream's frames no longer apply.
    pub fn restart_clients(&self) {
        let hello = self.hello();
        for c in self.clients.lock().iter() {
            if c.window_mode.load(Ordering::Relaxed) {
                continue;
            }
            c.inflight.lock().clear();
            c.started.store(false, Ordering::Relaxed);
            c.needs_keyframe.store(true, Ordering::Relaxed);
            c.send(Out::Text(hello.clone()));
        }
    }

    pub fn broadcast(&self, m: impl Fn() -> Out) {
        for c in self.clients.lock().iter() {
            c.send(m());
        }
    }

    pub fn any_audio_client(&self) -> bool {
        self.clients
            .lock()
            .iter()
            .any(|c| c.audio.load(Ordering::Relaxed))
    }

    /// Sends an already-tagged audio packet to every opted-in client with bounded
    /// backpressure. Returns the number of clients that accepted it.
    pub fn broadcast_audio(&self, packet: Bytes) -> usize {
        let mut sent = 0;
        for c in self.clients.lock().iter() {
            if c.send_audio(packet.clone()) {
                sent += 1;
            }
        }
        sent
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_packet_framing_and_tag() {
        assert!(build_audio_packet(&[]).is_none());
        let pkt = build_audio_packet(&[0xaa, 0xbb, 0xcc]).unwrap();
        assert_eq!(pkt.as_ref(), &[AUDIO_TAG, 0xaa, 0xbb, 0xcc]);
        assert_eq!(AUDIO_TAG, 0x02);
    }

    #[test]
    fn audio_broadcast_routes_only_to_opted_in_clients() {
        let hub = Hub::new();
        let (tx1, mut rx1) = mpsc::unbounded_channel();
        let (tx2, mut rx2) = mpsc::unbounded_channel();
        let c1 = hub.add_client(tx1);
        let _c2 = hub.add_client(tx2);
        assert!(!hub.any_audio_client());
        c1.audio.store(true, Ordering::Relaxed);
        assert!(hub.any_audio_client());

        let pkt = build_audio_packet(&[1, 2, 3]).unwrap();
        assert_eq!(hub.broadcast_audio(pkt.clone()), 1);
        assert!(matches!(rx1.try_recv(), Ok(Out::Audio(b)) if b == pkt));
        assert!(rx2.try_recv().is_err());
    }

    #[test]
    fn audio_backpressure_caps_queue_and_recovers() {
        let hub = Hub::new();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let c = hub.add_client(tx);
        c.audio.store(true, Ordering::Relaxed);
        let pkt = build_audio_packet(&[9, 8]).unwrap();
        for _ in 0..MAX_AUDIO_QUEUED {
            assert!(c.send_audio(pkt.clone()));
        }
        // Next packet must drop rather than grow the queue unboundedly.
        assert!(!c.send_audio(pkt.clone()));
        assert_eq!(c.audio_queued.load(Ordering::Relaxed), MAX_AUDIO_QUEUED);

        // Draining one frees one slot.
        assert!(matches!(rx.try_recv(), Ok(Out::Audio(_))));
        c.on_audio_dequeued();
        assert_eq!(c.audio_queued.load(Ordering::Relaxed), MAX_AUDIO_QUEUED - 1);
        assert!(c.send_audio(pkt));
    }
}
