//! The target's screen, as an HDMI-to-USB dongle sees it.
//!
//! A [`Source`] is the dongle, read by what the system offers: V4L2 on Linux,
//! AVFoundation on macOS. A [`Camera`] keeps its latest frame at hand while
//! somebody looks, and lets go of the dongle once nobody has for a while.
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::picture::{self, Detail, Gray, Picture, Rgb};
use crate::{Error, Result};

#[cfg(target_os = "macos")]
mod avfoundation;
#[cfg(target_os = "linux")]
mod v4l2;

/// The dongle is let go when nobody has looked for this long.
const IDLE: Duration = Duration::from_secs(120);
/// Pictures dropped after opening the dongle: the first ones can be half filled.
const FIRST_DROPPED: u32 = 5;
/// Longest wait for a picture.
const PATIENCE: Duration = Duration::from_secs(5);

/// One picture of the screen, still as it came.
#[derive(Clone)]
pub struct Frame {
    /// When it arrived.
    pub at: Instant,
    pub data: Arc<Data>,
}

pub enum Data {
    Jpeg(Vec<u8>),
    /// Blue, green, red and an unused byte; each row takes `stride` bytes.
    Bgrx {
        width: usize,
        height: usize,
        stride: usize,
        bytes: Vec<u8>,
    },
    Rgb(Rgb),
}

impl Data {
    /// None if the frame is damaged.
    pub fn rgb(&self) -> Option<Rgb> {
        match self {
            Self::Jpeg(file) => picture::read_jpeg(file, Detail::Full),
            Self::Bgrx { width, height, stride, bytes } => {
                let rows = bytes.chunks(*stride).take(*height);
                let pixels =
                    rows.flat_map(|row| row[..width * 4].as_chunks::<4>().0.iter().flat_map(|p| [p[2], p[1], p[0]]));
                Some(Picture { width: *width, height: *height, pixels: pixels.collect() })
            }
            Self::Rgb(picture) => Some(picture.clone()),
        }
    }

    pub fn gray(&self, detail: Detail) -> Option<Gray> {
        if let Self::Jpeg(file) = self {
            return picture::read_jpeg(file, detail);
        }
        let gray = match self {
            Self::Rgb(picture) => picture.gray(),
            _ => self.rgb()?.gray(),
        };
        Some(match detail {
            Detail::Full => gray,
            Detail::Eighth => gray.scaled(None, gray.width.div_ceil(8), gray.height.div_ceil(8)),
        })
    }
}

/// Where frames come from.
pub trait Source: Send + Sync {
    /// False if the dongle is known not to be plugged in. Does not open it.
    fn is_present(&self) -> bool;
    /// Opens the dongle and hands its frames over until `deliver` returns false.
    fn stream(&self, deliver: &mut dyn FnMut(Frame) -> bool) -> Result<()>;
}

/// The dongle called `device` on this machine.
pub fn dongle(device: &str, width: u32, height: u32) -> Box<dyn Source> {
    #[cfg(target_os = "linux")]
    return Box::new(v4l2::V4l2 { device: device.to_owned(), width, height });
    #[cfg(target_os = "macos")]
    return Box::new(avfoundation::AvFoundation { device: device.to_owned(), width, height });
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        struct None;
        impl Source for None {
            fn is_present(&self) -> bool {
                false
            }
            fn stream(&self, _: &mut dyn FnMut(Frame) -> bool) -> Result<()> {
                Err(Error::Screen("reading a capture dongle is supported on Linux and macOS only".into()))
            }
        }
        _ = (device, width, height);
        Box::new(None)
    }
}

/// The dongle and its latest frame. Clones share both.
#[derive(Clone)]
pub struct Camera {
    source: Arc<dyn Source>,
    shared: Arc<Shared>,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    changed: Condvar,
}

#[derive(Default)]
struct State {
    latest: Option<Frame>,
    failure: Option<Error>,
    streaming: bool,
    asked_at: Option<Instant>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Camera {
    pub fn new(source: Box<dyn Source>) -> Self {
        Self { source: source.into(), shared: Arc::default() }
    }

    pub fn is_present(&self) -> bool {
        self.source.is_present()
    }

    /// The latest frame, if the dongle is being read already.
    pub fn latest(&self) -> Option<Frame> {
        self.shared.lock().latest.clone()
    }

    /// The first frame that arrives later than `after`.
    pub fn frame(&self, after: Instant) -> Result<Frame> {
        self.frame_before(after, Instant::now().max(after) + PATIENCE)
    }

    fn frame_before(&self, after: Instant, deadline: Instant) -> Result<Frame> {
        let mut state = self.shared.lock();
        state.asked_at = Some(Instant::now());
        state.failure = None;
        loop {
            if let Some(failure) = state.failure.clone() {
                return Err(failure);
            }
            if !state.streaming {
                state.streaming = true;
                let camera = self.clone();
                std::thread::spawn(move || camera.stream());
            }
            if let Some(frame) = state.latest.as_ref().filter(|frame| frame.at > after) {
                return Ok(frame.clone());
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(Error::Screen(
                    "the capture dongle sends no picture: is the target's HDMI cable plugged into it, and the target on?"
                        .into(),
                ));
            }
            state = self.shared.changed.wait_timeout(state, left).unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    /// Reads the first frame later than `after` that is not damaged.
    fn read<T>(&self, after: Instant, read: impl Fn(&Data) -> Option<T>) -> Result<(T, Instant)> {
        let deadline = Instant::now().max(after) + PATIENCE;
        let mut after = after;
        loop {
            let frame = self.frame_before(after, deadline)?;
            if let Some(picture) = read(&frame.data) {
                return Ok((picture, frame.at));
            }
            after = frame.at;
        }
    }

    pub fn rgb(&self, after: Instant) -> Result<(Rgb, Instant)> {
        self.read(after, Data::rgb)
    }

    pub fn gray(&self, after: Instant, detail: Detail) -> Result<(Gray, Instant)> {
        self.read(after, |data| data.gray(detail))
    }

    /// Runs on a thread of its own, from the first request until nobody asks any more.
    fn stream(&self) {
        let mut dropped = 0;
        let result = self.source.stream(&mut |frame| {
            if dropped < FIRST_DROPPED {
                dropped += 1;
                return true;
            }
            let mut state = self.shared.lock();
            state.latest = Some(frame);
            self.shared.changed.notify_all();
            state.asked_at.is_some_and(|at| at.elapsed() < IDLE)
        });
        let mut state = self.shared.lock();
        state.latest = None;
        state.streaming = false;
        state.failure = result.err();
        self.shared.changed.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// Frames of one level, which goes up by one each time; one in three is damaged.
    struct Counting(Arc<AtomicU32>);

    impl Source for Counting {
        fn is_present(&self) -> bool {
            true
        }
        fn stream(&self, deliver: &mut dyn FnMut(Frame) -> bool) -> Result<()> {
            for level in 0..60u8 {
                std::thread::sleep(Duration::from_millis(5));
                let mut picture = Rgb::new(64, 64);
                picture.pixels.fill(level);
                let mut file = picture.to_jpeg(90)?;
                if level % 3 == 0 {
                    file.truncate(300);
                }
                self.0.fetch_add(1, Ordering::Relaxed);
                if !deliver(Frame { at: Instant::now(), data: Arc::new(Data::Jpeg(file)) }) {
                    return Ok(());
                }
            }
            Err(Error::Screen("unplugged".into()))
        }
    }

    #[test]
    fn frames_are_as_fresh_as_asked_and_never_damaged() {
        let camera = Camera::new(Box::new(Counting(Arc::default())));
        assert!(camera.latest().is_none());
        let (first, at) = camera.gray(Instant::now(), Detail::Full).unwrap();
        assert!(first.pixels[0] >= FIRST_DROPPED as u8, "the first ones are dropped");
        let later = Instant::now() + Duration::from_millis(50);
        let (second, second_at) = camera.gray(later, Detail::Full).unwrap();
        assert!(second_at > later && second_at > at);
        assert_ne!(second.pixels[0] % 3, 0);
    }

    #[test]
    fn a_dongle_that_fails_says_so_then_is_tried_again() {
        let count = Arc::new(AtomicU32::new(0));
        let camera = Camera::new(Box::new(Counting(count.clone())));
        let far = Instant::now() + Duration::from_secs(3);
        assert_eq!(camera.frame(far).err(), Some(Error::Screen("unplugged".into())));
        assert_eq!(count.load(Ordering::Relaxed), 60);
        assert!(camera.frame(Instant::now()).is_ok());
    }

    #[test]
    fn rows_may_be_longer_than_the_picture() {
        let bytes = vec![1, 2, 3, 0, 4, 5, 6, 0, 9, 9, 9, 9, 7, 8, 9, 0, 10, 11, 12, 0, 9, 9, 9, 9];
        let picture = Data::Bgrx { width: 2, height: 2, stride: 12, bytes }.rgb().unwrap();
        assert_eq!(picture.pixels, [3, 2, 1, 6, 5, 4, 9, 8, 7, 12, 11, 10]);
    }
}
