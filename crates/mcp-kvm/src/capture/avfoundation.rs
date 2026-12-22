//! The dongle as macOS shows it: a camera, read through AVFoundation.
//!
//! Compiled for macOS, and written after a helper in Swift that did the same and
//! was used there; this version has not run on a Mac yet.
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use block2::RcBlock;
use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Bool, NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{AllocAnyThread, DefinedClass, define_class, msg_send};
use objc2_av_foundation::{
    AVAuthorizationStatus, AVCaptureConnection, AVCaptureDevice, AVCaptureDeviceDiscoverySession, AVCaptureDeviceInput,
    AVCaptureDevicePosition, AVCaptureDeviceTypeExternal, AVCaptureOutput, AVCaptureSession, AVCaptureVideoDataOutput,
    AVCaptureVideoDataOutputSampleBufferDelegate, AVMediaTypeVideo,
};
use objc2_core_media::{CMSampleBuffer, CMVideoFormatDescriptionGetDimensions};
use objc2_core_video::{
    CVPixelBuffer, CVPixelBufferGetBaseAddress, CVPixelBufferGetBytesPerRow, CVPixelBufferGetHeight,
    CVPixelBufferGetWidth, CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress,
    kCVPixelBufferPixelFormatTypeKey, kCVPixelFormatType_32BGRA,
};
use objc2_foundation::{NSArray, NSDictionary, NSNumber, NSString};

use super::{Data, Frame, Source};
use crate::{Error, Result};

/// A frame is 8 MB once decompressed by the system: this many per second are plenty to watch a screen.
const BETWEEN_FRAMES: Duration = Duration::from_millis(45);
const FRAMES_PER_SECOND: f64 = 30.0;

pub struct AvFoundation {
    pub device: String,
    pub width: u32,
    pub height: u32,
}

impl AvFoundation {
    fn cameras() -> Vec<Retained<AVCaptureDevice>> {
        // SAFETY: plain calls, on constants of the system.
        unsafe {
            let Some(video) = AVMediaTypeVideo else { return Vec::new() };
            let kinds = NSArray::from_slice(&[AVCaptureDeviceTypeExternal]);
            let search = AVCaptureDeviceDiscoverySession::discoverySessionWithDeviceTypes_mediaType_position(
                &kinds,
                Some(video),
                AVCaptureDevicePosition::Unspecified,
            );
            search.devices().to_vec()
        }
    }

    fn find(&self) -> Result<Retained<AVCaptureDevice>> {
        let cameras = Self::cameras();
        // SAFETY: reads a property of an object that is alive.
        let name = |camera: &AVCaptureDevice| unsafe { camera.localizedName() }.to_string();
        if let Some(found) = cameras.iter().find(|camera| name(camera) == self.device) {
            return Ok(found.clone());
        }
        let present: Vec<String> = cameras.iter().map(|camera| format!("{:?}", name(camera))).collect();
        let present = if present.is_empty() { "none".into() } else { present.join(", ") };
        Err(Error::Screen(format!("capture dongle {:?} not found; external cameras present: {present}", self.device)))
    }
}

impl Source for AvFoundation {
    fn is_present(&self) -> bool {
        self.find().is_ok()
    }

    fn stream(&self, deliver: &mut dyn FnMut(Frame) -> bool) -> Result<()> {
        ask_for_access()?;
        let camera = self.find()?;
        let (sender, frames) = mpsc::sync_channel(1);
        let session = Session::start(&camera, self, sender)?;
        let mut last = Instant::now();
        loop {
            match frames.recv_timeout(Duration::from_secs(1)) {
                Ok(frame) => {
                    last = frame.at;
                    if !deliver(frame) {
                        break;
                    }
                }
                // SAFETY: reads a property of an object that is alive.
                Err(RecvTimeoutError::Timeout) if unsafe { camera.isConnected() } => {
                    if last.elapsed() > Duration::from_secs(8) {
                        return Err(Error::Screen(format!(
                            "capture dongle {:?} is open but sends nothing",
                            self.device
                        )));
                    }
                }
                Err(_) => return Err(Error::Screen("the capture dongle was unplugged".into())),
            }
        }
        drop(session);
        Ok(())
    }
}

/// The dongle is a camera, and macOS asks the person at the machine before showing one to a program.
fn ask_for_access() -> Result<()> {
    // SAFETY: plain calls, on a constant of the system; the block only uses what it owns.
    let status = unsafe {
        let video = AVMediaTypeVideo.ok_or_else(|| Error::Screen("this macOS has no video capture".into()))?;
        if AVCaptureDevice::authorizationStatusForMediaType(video) == AVAuthorizationStatus::NotDetermined {
            let (sender, answered) = mpsc::channel();
            let answer = RcBlock::new(move |_: Bool| {
                sender.send(()).ok();
            });
            AVCaptureDevice::requestAccessForMediaType_completionHandler(video, &answer);
            answered.recv_timeout(Duration::from_secs(120)).ok();
        }
        AVCaptureDevice::authorizationStatusForMediaType(video)
    };
    if status == AVAuthorizationStatus::Authorized {
        return Ok(());
    }
    Err(Error::Screen(
        "access to the camera is denied: allow it for the application that runs this server, in System Settings > \
         Privacy & Security > Camera"
            .into(),
    ))
}

struct Received {
    frames: SyncSender<Frame>,
    last: Mutex<Option<Instant>>,
}

define_class!(
    // SAFETY: NSObject asks nothing of its subclasses, and this one has no Drop.
    #[unsafe(super(NSObject))]
    #[name = "McpKvmFrames"]
    #[ivars = Received]
    struct Frames;

    // SAFETY: the protocol asks nothing more.
    unsafe impl NSObjectProtocol for Frames {}

    // SAFETY: the signature is that of the protocol.
    unsafe impl AVCaptureVideoDataOutputSampleBufferDelegate for Frames {
        #[unsafe(method(captureOutput:didOutputSampleBuffer:fromConnection:))]
        unsafe fn received(&self, _: &AVCaptureOutput, sample: &CMSampleBuffer, _: &AVCaptureConnection) {
            let now = Instant::now();
            let mut last = self.ivars().last.lock().unwrap_or_else(|e| e.into_inner());
            if last.is_some_and(|last| now - last < BETWEEN_FRAMES) {
                return;
            }
            // SAFETY: the sample is alive for the length of this call.
            let Some(data) = (unsafe { sample.image_buffer() }).and_then(|pixels| copy(&pixels)) else { return };
            // The reader is behind: this frame would be late already.
            if !matches!(
                self.ivars().frames.try_send(Frame { at: now, data: Arc::new(data) }),
                Err(TrySendError::Full(_))
            ) {
                *last = Some(now);
            }
        }
    }
);

fn copy(pixels: &CVPixelBuffer) -> Option<Data> {
    let (width, height, stride) =
        (CVPixelBufferGetWidth(pixels), CVPixelBufferGetHeight(pixels), CVPixelBufferGetBytesPerRow(pixels));
    // SAFETY: the memory is read between the lock and its release, over the size that the buffer declares.
    unsafe {
        if CVPixelBufferLockBaseAddress(pixels, CVPixelBufferLockFlags::ReadOnly) != 0 {
            return None;
        }
        let start = CVPixelBufferGetBaseAddress(pixels).cast::<u8>();
        let bytes = (!start.is_null()).then(|| std::slice::from_raw_parts(start, stride * height).to_vec());
        CVPixelBufferUnlockBaseAddress(pixels, CVPixelBufferLockFlags::ReadOnly);
        bytes.map(|bytes| Data::Bgrx { width, height, stride, bytes })
    }
}

/// The dongle, sending frames until this is dropped.
struct Session {
    session: Retained<AVCaptureSession>,
    _delegate: Retained<Frames>,
}

impl Drop for Session {
    fn drop(&mut self) {
        // SAFETY: may be called at any time, from any thread but that of the frames.
        unsafe { self.session.stopRunning() };
    }
}

impl Session {
    fn start(camera: &AVCaptureDevice, wanted: &AvFoundation, frames: SyncSender<Frame>) -> Result<Self> {
        let failed = |what: &str| Error::Screen(format!("capture dongle {:?}: {what}", wanted.device));
        // SAFETY: the calls are made in the order that AVFoundation asks for, on objects that are alive. The format
        // and the frame duration are among those the camera has just listed: another would raise an exception.
        unsafe {
            // Among the modes of this size, the one that runs fastest is the compressed one: the dongle needs it to
            // go beyond 5 frames per second.
            let formats = camera.formats();
            let best = formats
                .iter()
                .filter(|format| {
                    let size = CMVideoFormatDescriptionGetDimensions(&format.formatDescription());
                    (size.width, size.height) == (wanted.width as i32, wanted.height as i32)
                })
                .max_by(|a, b| {
                    let fastest = |format: &objc2_av_foundation::AVCaptureDeviceFormat| {
                        format.videoSupportedFrameRateRanges().iter().map(|r| r.maxFrameRate()).fold(0.0, f64::max)
                    };
                    fastest(a).total_cmp(&fastest(b))
                })
                .ok_or_else(|| failed(&format!("no {}x{} mode", wanted.width, wanted.height)))?;
            let distance = |rate: f64| (rate - FRAMES_PER_SECOND).abs();
            let rates = best.videoSupportedFrameRateRanges();
            let rate = rates
                .iter()
                .min_by(|a, b| distance(a.maxFrameRate()).total_cmp(&distance(b.maxFrameRate())))
                .ok_or_else(|| failed("no frame rate"))?;

            let output = AVCaptureVideoDataOutput::new();
            let key = &*std::ptr::from_ref(kCVPixelBufferPixelFormatTypeKey).cast::<NSString>();
            let format = NSNumber::new_u32(kCVPixelFormatType_32BGRA);
            let value: &AnyObject = &format;
            output.setVideoSettings(Some(&NSDictionary::from_slices(&[key], &[value])));
            output.setAlwaysDiscardsLateVideoFrames(true);
            let delegate = Frames::alloc().set_ivars(Received { frames, last: Mutex::new(None) });
            let delegate: Retained<Frames> = msg_send![super(delegate), init];
            let queue = DispatchQueue::new("mcp-kvm.capture", None);
            output.setSampleBufferDelegate_queue(Some(ProtocolObject::from_ref(&*delegate)), Some(&queue));

            let input = AVCaptureDeviceInput::deviceInputWithDevice_error(camera)
                .map_err(|e| failed(&e.localizedDescription().to_string()))?;
            let session = AVCaptureSession::new();
            session.beginConfiguration();
            if !session.canAddInput(&input) || !session.canAddOutput(&output) {
                return Err(failed("it cannot be read (is another application using it?)"));
            }
            session.addInput(&input);
            session.addOutput(&output);
            session.commitConfiguration();
            // The camera stays locked while the session starts: it would go back to its usual mode otherwise.
            camera.lockForConfiguration().map_err(|e| failed(&e.localizedDescription().to_string()))?;
            camera.setActiveFormat(&best);
            camera.setActiveVideoMinFrameDuration(rate.minFrameDuration());
            camera.setActiveVideoMaxFrameDuration(rate.minFrameDuration());
            session.startRunning();
            camera.unlockForConfiguration();
            Ok(Self { session, _delegate: delegate })
        }
    }
}
