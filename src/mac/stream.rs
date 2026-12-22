//! ScreenCaptureKit streams: one display, with a Rust callback for every sample buffer
//! (video frames for capture, system audio for the audio module).

use super::ffi::CMSampleBufferRef;
use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{define_class, msg_send, AnyThread, DefinedClass};
use objc2_core_media::CMSampleBuffer;
use objc2_foundation::{NSArray, NSError, NSObject, NSObjectProtocol};
use objc2_screen_capture_kit::{
    SCContentFilter, SCDisplay, SCShareableContent, SCStream, SCStreamConfiguration,
    SCStreamDelegate, SCStreamOutput, SCStreamOutputType, SCWindow,
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

pub use objc2_screen_capture_kit::SCStreamOutputType as OutputType;

type Handler = Box<dyn Fn(CMSampleBufferRef, SCStreamOutputType) + Send + Sync>;

pub struct Ivars {
    handler: Handler,
    stopped: Arc<AtomicBool>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements and Output doesn't implement Drop.
    #[unsafe(super(NSObject))]
    #[name = "VoxlStreamOutput"]
    #[ivars = Ivars]
    struct Output;

    unsafe impl NSObjectProtocol for Output {}

    unsafe impl SCStreamOutput for Output {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn did_output(&self, _stream: &SCStream, sample: &CMSampleBuffer, ty: SCStreamOutputType) {
            (self.ivars().handler)(sample as *const CMSampleBuffer as CMSampleBufferRef, ty);
        }
    }

    unsafe impl SCStreamDelegate for Output {
        #[unsafe(method(stream:didStopWithError:))]
        fn did_stop(&self, _stream: &SCStream, error: &NSError) {
            log::warn!("screen capture stopped: {}", error.localizedDescription());
            self.ivars().stopped.store(true, Ordering::Relaxed);
        }
    }
);

impl Output {
    fn new(handler: Handler, stopped: Arc<AtomicBool>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(Ivars { handler, stopped });
        unsafe { msg_send![super(this), init] }
    }
}

/// Objective-C objects handed between threads: ScreenCaptureKit objects may be used
/// from any thread.
struct SendBox<T>(T);
unsafe impl<T> Send for SendBox<T> {}

/// A running capture; stops when dropped.
pub struct Stream {
    stream: SendBox<Retained<SCStream>>,
    _output: SendBox<Retained<Output>>,
    _queues: Vec<SendBox<dispatch2::DispatchRetained<DispatchQueue>>>,
    /// Set when ScreenCaptureKit ends the stream (display gone, permission revoked).
    pub stopped: Arc<AtomicBool>,
    /// Set once stopCapture has been sent, so a failed start that was torn down
    /// explicitly is not stopped a second time when dropped.
    stop_sent: AtomicBool,
}

/// How long one wait on a ScreenCaptureKit reply lasts before voxl says it is waiting.
const REPLY_WAIT: Duration = Duration::from_secs(10);

/// A ScreenCaptureKit reply channel plus the completion block that sends to it. The
/// block is kept alive until the reply arrives, even if callers stop waiting.
type ShareReply = Result<SendBox<Retained<SCShareableContent>>, String>;
struct PendingShare {
    rx: mpsc::Receiver<ShareReply>,
    _block: SendBox<block2::RcBlock<dyn Fn(*mut SCShareableContent, *mut NSError)>>,
}

/// The one shareable-content request that has been sent but not answered yet.
static PENDING_SHARE: Mutex<Option<PendingShare>> = Mutex::new(None);

/// Set while ScreenCaptureKit has not answered for longer than REPLY_WAIT, e.g. while
/// macOS waits for someone to answer a screen-recording consent alert.
static WAITING: AtomicBool = AtomicBool::new(false);

/// True while capture is waiting for ScreenCaptureKit (or screen-recording approval).
pub fn waiting_for_capture() -> bool {
    WAITING.load(Ordering::Relaxed)
}

fn set_waiting(on: bool, what: &str) {
    let was = WAITING.swap(on, Ordering::Relaxed);
    if on && !was {
        log::warn!(
            "waiting for screen-recording approval: ScreenCaptureKit has not answered {what} for {} s; keeping this one request open and not exiting (if an alert asking to bypass the system private window picker is on screen, click Allow)",
            REPLY_WAIT.as_secs()
        );
    } else if !on && was {
        log::info!("ScreenCaptureKit answered {what}; no longer waiting");
    }
}

/// The displays and windows ScreenCaptureKit lets this process capture. At most one
/// request is outstanding: while an earlier one is unanswered, callers keep waiting on
/// it instead of sending a new one, so a pending consent alert never gets duplicates.
/// Never gives up on a slow reply; errors are only ScreenCaptureKit's own.
pub(crate) fn shareable_content() -> Result<Retained<SCShareableContent>, String> {
    let mut pending = PENDING_SHARE.lock().unwrap_or_else(|e| e.into_inner());
    if pending.is_none() {
        let (tx, rx) = mpsc::channel::<ShareReply>();
        let block =
            block2::RcBlock::new(move |content: *mut SCShareableContent, err: *mut NSError| {
                let r = match unsafe { Retained::retain(content) } {
                    Some(c) => Ok(SendBox(c)),
                    None => Err(unsafe { err.as_ref() }
                        .map(|e| e.localizedDescription().to_string())
                        .unwrap_or_else(|| "no shareable content".into())),
                };
                let _ = tx.send(r);
            });
        unsafe { SCShareableContent::getShareableContentWithCompletionHandler(&block) };
        *pending = Some(PendingShare {
            rx,
            _block: SendBox(block),
        });
    }
    let mut waited = 0u64;
    let reply = loop {
        let rx = &pending.as_ref().expect("pending request").rx;
        match rx.recv_timeout(REPLY_WAIT) {
            Ok(r) => break Some(r),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                waited += REPLY_WAIT.as_secs();
                set_waiting(true, "the display list");
                if waited % 60 == 0 {
                    log::warn!("still waiting for screen-recording approval ({waited} s so far)");
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break None,
        }
    };
    *pending = None;
    drop(pending);
    set_waiting(false, "the display list");
    match reply {
        Some(Ok(c)) => Ok(c.0),
        Some(Err(e)) => Err(format!(
            "{e} (is Screen Recording allowed in System Settings > Privacy & Security?)"
        )),
        None => Err("ScreenCaptureKit dropped the display list request".into()),
    }
}

fn shareable_display(id: u32) -> Result<Retained<SCDisplay>, String> {
    let content = shareable_content()?;
    unsafe { content.displays() }
        .iter()
        .find(|d| unsafe { d.displayID() } == id)
        .ok_or_else(|| {
            format!("display {id} is not available for capture (is Screen Recording allowed in System Settings > Privacy & Security?)")
        })
}

/// Stops a stream whose start failed, so a failed capture does not leave a
/// ScreenCaptureKit connection to replayd behind for the next attempt.
fn stop_failed_start(stream: &SCStream) {
    let (tx, rx) = mpsc::channel::<()>();
    let done = block2::RcBlock::new(move |_err: *mut NSError| {
        let _ = tx.send(());
    });
    unsafe { stream.stopCaptureWithCompletionHandler(Some(&done)) };
    let _ = rx.recv_timeout(Duration::from_secs(2));
}

/// Starts capturing `display` with required outputs in `types` and best-effort
/// `optional_types` (each optional output gets its own serial dispatch queue and
/// logs a warning instead of failing capture if ScreenCaptureKit refuses it).
pub fn start(
    display: u32,
    name: &str,
    types: &[SCStreamOutputType],
    optional_types: &[SCStreamOutputType],
    configure: impl FnOnce(&SCStreamConfiguration),
    handler: impl Fn(CMSampleBufferRef, SCStreamOutputType) + Send + Sync + 'static,
) -> Result<Stream, String> {
    let d = shareable_display(display)?;
    let stopped = Arc::new(AtomicBool::new(false));
    let output = Output::new(Box::new(handler), stopped.clone());
    let queue = DispatchQueue::new(&format!("voxl.{name}"), None);
    let mut queues = Vec::with_capacity(1 + optional_types.len());
    let stream = unsafe {
        let filter = SCContentFilter::initWithDisplay_excludingWindows(
            SCContentFilter::alloc(),
            &d,
            &NSArray::new(),
        );
        let cfg = SCStreamConfiguration::new();
        configure(&cfg);
        let stream = SCStream::initWithFilter_configuration_delegate(
            SCStream::alloc(),
            &filter,
            &cfg,
            Some(ProtocolObject::from_ref(&*output)),
        );
        for &ty in types {
            stream
                .addStreamOutput_type_sampleHandlerQueue_error(
                    ProtocolObject::from_ref(&*output),
                    ty,
                    Some(&queue),
                )
                .map_err(|e| format!("adding a stream output: {}", e.localizedDescription()))?;
        }
        for (i, &ty) in optional_types.iter().enumerate() {
            let opt_q = DispatchQueue::new(&format!("voxl.{name}.opt{i}"), None);
            match stream.addStreamOutput_type_sampleHandlerQueue_error(
                ProtocolObject::from_ref(&*output),
                ty,
                Some(&opt_q),
            ) {
                Ok(()) => queues.push(SendBox(opt_q)),
                Err(e) => log::warn!(
                    "optional ScreenCaptureKit output {ty:?} failed ({}); continuing without it",
                    e.localizedDescription()
                ),
            }
        }
        stream
    };
    queues.push(SendBox(queue));
    let (tx, rx) = mpsc::channel::<Option<String>>();
    let done = block2::RcBlock::new(move |err: *mut NSError| {
        let _ = tx.send(unsafe { err.as_ref() }.map(|e| e.localizedDescription().to_string()));
    });
    unsafe { stream.startCaptureWithCompletionHandler(Some(&done)) };
    // Like the display list, a slow start is waited out rather than abandoned: dropping
    // the stream here and starting another would add another capture request.
    loop {
        match rx.recv_timeout(REPLY_WAIT) {
            Ok(None) => break,
            Ok(Some(e)) => {
                set_waiting(false, "the capture start");
                // Tear the failed stream down explicitly before the caller retries.
                stop_failed_start(&stream);
                return Err(format!("starting capture: {e}"));
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                set_waiting(false, "the capture start");
                stop_failed_start(&stream);
                return Err("starting capture: ScreenCaptureKit dropped the request".into());
            }
            Err(mpsc::RecvTimeoutError::Timeout) => set_waiting(true, "the capture start"),
        }
    }
    set_waiting(false, "the capture start");
    Ok(Stream {
        stream: SendBox(stream),
        _output: SendBox(output),
        _queues: queues,
        stopped,
        stop_sent: AtomicBool::new(false),
    })
}

/// Starts capturing a single desktop-independent window (`--window-mode`).
/// Uses `SCContentFilter::initWithDesktopIndependentWindow` so the client receives
/// only that window at native sharpness; dropping the returned `Stream` stops it
/// and waits for `stopCaptureWithCompletionHandler` so zero `replayd` streams leak.
pub fn start_window(
    window: &SCWindow,
    name: &str,
    configure: impl FnOnce(&SCStreamConfiguration),
    handler: impl Fn(CMSampleBufferRef, SCStreamOutputType) + Send + Sync + 'static,
) -> Result<Stream, String> {
    let stopped = Arc::new(AtomicBool::new(false));
    let output = Output::new(Box::new(handler), stopped.clone());
    let queue = DispatchQueue::new(&format!("voxl.{name}"), None);
    let stream = unsafe {
        let filter = SCContentFilter::initWithDesktopIndependentWindow(
            SCContentFilter::alloc(),
            window,
        );
        let cfg = SCStreamConfiguration::new();
        configure(&cfg);
        let stream = SCStream::initWithFilter_configuration_delegate(
            SCStream::alloc(),
            &filter,
            &cfg,
            Some(ProtocolObject::from_ref(&*output)),
        );
        stream
            .addStreamOutput_type_sampleHandlerQueue_error(
                ProtocolObject::from_ref(&*output),
                SCStreamOutputType::Screen,
                Some(&queue),
            )
            .map_err(|e| format!("adding a window stream output: {}", e.localizedDescription()))?;
        stream
    };
    let (tx, rx) = mpsc::channel::<Option<String>>();
    let done = block2::RcBlock::new(move |err: *mut NSError| {
        let _ = tx.send(unsafe { err.as_ref() }.map(|e| e.localizedDescription().to_string()));
    });
    unsafe { stream.startCaptureWithCompletionHandler(Some(&done)) };
    match rx.recv_timeout(REPLY_WAIT) {
        Ok(None) => {}
        Ok(Some(e)) => {
            stop_failed_start(&stream);
            return Err(format!("starting window capture: {e}"));
        }
        Err(_) => {
            stop_failed_start(&stream);
            return Err("starting window capture timed out".into());
        }
    }
    Ok(Stream {
        stream: SendBox(stream),
        _output: SendBox(output),
        _queues: vec![SendBox(queue)],
        stopped,
        stop_sent: AtomicBool::new(false),
    })
}

impl Stream {
    /// Stops the ScreenCaptureKit stream and waits (up to 2 s) for the stop to finish,
    /// so its connection to replayd is closed before another stream starts.
    fn stop(&self) {
        if self.stop_sent.swap(true, Ordering::Relaxed) {
            return;
        }
        let (tx, rx) = mpsc::channel::<()>();
        let done = block2::RcBlock::new(move |_err: *mut NSError| {
            let _ = tx.send(());
        });
        unsafe { self.stream.0.stopCaptureWithCompletionHandler(Some(&done)) };
        let _ = rx.recv_timeout(Duration::from_secs(2));
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        // Wait for the stop, so a stream started right after (new size) doesn't overlap.
        self.stop();
    }
}

/// Delay before capture attempt number `failures` + 1 after that many failures in a
/// row: 5 s, 10 s, 20 s, then 30 s. Keeps a failing capture from reconnecting to
/// replayd every couple of seconds.
pub fn retry_delay(failures: u32) -> Duration {
    Duration::from_secs((5u64 << failures.min(3)).min(30))
}

#[cfg(test)]
mod tests {
    #[test]
    fn retry_delay_backs_off_from_5_to_30_s() {
        let d: Vec<u64> = (0..8).map(|n| super::retry_delay(n).as_secs()).collect();
        assert_eq!(d, [5, 10, 20, 30, 30, 30, 30, 30]);
    }
}
