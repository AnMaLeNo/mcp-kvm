//! Reads the dongle through the kernel's V4L2 interface, in its compressed mode.
//!
//! Nine requests to the kernel are all it takes, so they are written here rather
//! than through a library that needs a C compiler to be built.
use std::fs::{self, File, OpenOptions};
use std::io::{Error as IoError, ErrorKind};
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::{Data, Frame, Source};
use crate::picture::is_whole_jpeg;
use crate::{Error, Result};

const FRAMES_PER_SECOND: u32 = 30;
/// Frames the kernel may keep for us.
const BUFFERS: u32 = 4;
/// The dongle is given up when it has sent nothing at all for this long.
const SILENCE: Duration = Duration::from_secs(6);

pub struct V4l2 {
    /// Name of the dongle, or path of its node (`/dev/video0`).
    pub device: String,
    pub width: u32,
    pub height: u32,
}

impl V4l2 {
    fn node(&self) -> Result<PathBuf> {
        if self.device.starts_with('/') {
            return Ok(self.device.clone().into());
        }
        // A dongle has two nodes under one name: the frames come from the first.
        let wanted = self.device.to_lowercase();
        let nodes = fs::read_dir("/sys/class/video4linux").into_iter().flatten().flatten();
        let named = nodes.filter_map(|node| {
            let number: u32 = node.file_name().to_str()?.strip_prefix("video")?.parse().ok()?;
            let name = fs::read_to_string(node.path().join("name")).ok()?;
            name.to_lowercase().contains(&wanted).then_some(number)
        });
        let first = named.min().ok_or_else(|| {
            Error::Screen(format!(
                "capture dongle {:?} not found: set KVM_CAPTURE_DEVICE to its name, as in \
                 /sys/class/video4linux/video*/name, or to its /dev/video path",
                self.device
            ))
        })?;
        Ok(format!("/dev/video{first}").into())
    }
}

impl Source for V4l2 {
    fn is_present(&self) -> bool {
        self.node().is_ok_and(|node| node.exists())
    }

    fn stream(&self, deliver: &mut dyn FnMut(Frame) -> bool) -> Result<()> {
        let node = self.node()?;
        let failed = |what: &str, e: IoError| {
            let why = match e.kind() {
                ErrorKind::PermissionDenied => "not allowed: this account must be in the group \"video\"".into(),
                ErrorKind::ResourceBusy => "another program is reading it".into(),
                ErrorKind::NotFound => "it is not plugged in".into(),
                _ => e.to_string(),
            };
            Error::Screen(format!("cannot {what} the capture dongle ({}): {why}", node.display()))
        };
        let file = OpenOptions::new().read(true).write(true).open(&node).map_err(|e| failed("open", e))?;
        let stream = Stream::start(file, self.width, self.height).map_err(|e| failed("start", e))?;
        let mut last = Instant::now();
        loop {
            match stream.next(Duration::from_millis(500)) {
                Ok(Some(file)) => {
                    last = Instant::now();
                    let frame = file.map(|file| Frame { at: last, data: Arc::new(Data::Jpeg(file)) });
                    if frame.is_some_and(|frame| !deliver(frame)) {
                        return Ok(());
                    }
                }
                Ok(None) if last.elapsed() < SILENCE => {}
                Ok(None) => return Err(failed("read", IoError::other("it sends nothing"))),
                Err(e) => return Err(failed("read", e)),
            }
        }
    }
}

/// The dongle sending frames, until dropped.
struct Stream {
    file: File,
    buffers: Vec<Mapping>,
}

struct Mapping {
    start: *mut libc::c_void,
    length: usize,
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: mapped by `Stream::start` with this length, and nothing keeps a reference into it.
        unsafe { libc::munmap(self.start, self.length) };
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        let kind = CAPTURE;
        request(&self.file, STREAM_OFF, &mut { kind }).ok();
    }
}

impl Stream {
    fn start(file: File, width: u32, height: u32) -> Result<Self, IoError> {
        let mut format =
            Format { kind: CAPTURE, picture: PictureFormat { width, height, code: MJPEG, ..zeroed() }, ..zeroed() };
        request(&file, SET_FORMAT, &mut format)?;
        let got = format.picture;
        if (got.width, got.height, got.code) != (width, height, MJPEG) {
            return Err(IoError::other(format!("it has no compressed {width}x{height} mode")));
        }
        let mut rate = Rate { kind: CAPTURE, numerator: 1, denominator: FRAMES_PER_SECOND, ..zeroed() };
        // Another rate would do as well.
        request(&file, SET_RATE, &mut rate).ok();

        let mut wanted = Buffers { count: BUFFERS, kind: CAPTURE, memory: MAPPED, ..zeroed() };
        request(&file, REQUEST_BUFFERS, &mut wanted)?;
        let mut stream = Self { file, buffers: Vec::new() };
        for index in 0..wanted.count {
            let mut buffer = Buffer { index, kind: CAPTURE, memory: MAPPED, ..zeroed() };
            request(&stream.file, QUERY_BUFFER, &mut buffer)?;
            let length = buffer.length as usize;
            // SAFETY: a new mapping of `length` bytes that the kernel has just described; checked below.
            let start = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    length,
                    libc::PROT_READ,
                    libc::MAP_SHARED,
                    stream.file.as_raw_fd(),
                    buffer.offset as libc::off_t,
                )
            };
            if start == libc::MAP_FAILED {
                return Err(IoError::last_os_error());
            }
            stream.buffers.push(Mapping { start, length });
            request(&stream.file, QUEUE, &mut buffer)?;
        }
        request(&stream.file, STREAM_ON, &mut { CAPTURE })?;
        Ok(stream)
    }

    /// Waits for a packet. The inner option is None for one that holds no picture.
    fn next(&self, timeout: Duration) -> Result<Option<Option<Vec<u8>>>, IoError> {
        let mut poll = libc::pollfd { fd: self.file.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: one valid entry, for the duration of the call.
        match unsafe { libc::poll(&mut poll, 1, timeout.as_millis() as libc::c_int) } {
            -1 => {
                let error = IoError::last_os_error();
                return if error.kind() == ErrorKind::Interrupted { Ok(None) } else { Err(error) };
            }
            0 => return Ok(None),
            _ if poll.revents & libc::POLLIN == 0 => return Err(IoError::other("it was unplugged")),
            _ => {}
        }
        let mut buffer = Buffer { kind: CAPTURE, memory: MAPPED, ..zeroed() };
        request(&self.file, DEQUEUE, &mut buffer)?;
        let mapping = self.buffers.get(buffer.index as usize).ok_or_else(|| IoError::other("unknown buffer"))?;
        let used = (buffer.used as usize).min(mapping.length);
        // SAFETY: the kernel does not write to a buffer between DEQUEUE and QUEUE,
        // and the slice does not outlive the copy.
        let bytes = unsafe { std::slice::from_raw_parts(mapping.start.cast::<u8>(), used) };
        let whole = buffer.flags & DAMAGED == 0 && is_whole_jpeg(bytes);
        let picture = whole.then(|| bytes.to_vec());
        request(&self.file, QUEUE, &mut buffer)?;
        Ok(Some(picture))
    }
}

// -- the kernel's interface (linux/videodev2.h, 64-bit) -----------------------

const CAPTURE: u32 = 1;
const MAPPED: u32 = 1;
const DAMAGED: u32 = 0x40;
const MJPEG: u32 = u32::from_le_bytes(*b"MJPG");

const fn both_ways(number: u32, size: usize) -> libc::c_ulong {
    (3 << 30 | (size as u32) << 16 | (b'V' as u32) << 8 | number) as libc::c_ulong
}

const fn to_kernel(number: u32, size: usize) -> libc::c_ulong {
    (1 << 30 | (size as u32) << 16 | (b'V' as u32) << 8 | number) as libc::c_ulong
}

const SET_FORMAT: libc::c_ulong = both_ways(5, size_of::<Format>());
const REQUEST_BUFFERS: libc::c_ulong = both_ways(8, size_of::<Buffers>());
const QUERY_BUFFER: libc::c_ulong = both_ways(9, size_of::<Buffer>());
const QUEUE: libc::c_ulong = both_ways(15, size_of::<Buffer>());
const DEQUEUE: libc::c_ulong = both_ways(17, size_of::<Buffer>());
const STREAM_ON: libc::c_ulong = to_kernel(18, size_of::<u32>());
const STREAM_OFF: libc::c_ulong = to_kernel(19, size_of::<u32>());
const SET_RATE: libc::c_ulong = both_ways(22, size_of::<Rate>());

/// Types that the kernel fills, for which all zeros is a value.
///
/// # Safety
/// Only for structures made of integers.
unsafe trait Plain: Copy {}
// SAFETY: all four are made of integers.
unsafe impl Plain for Format {}
unsafe impl Plain for PictureFormat {}
unsafe impl Plain for Rate {}
unsafe impl Plain for Buffers {}
unsafe impl Plain for Buffer {}
unsafe impl Plain for u32 {}

fn zeroed<T: Plain>() -> T {
    // SAFETY: `Plain` promises that zeros are a value.
    unsafe { std::mem::zeroed() }
}

fn request<T: Plain>(file: &File, code: libc::c_ulong, value: &mut T) -> Result<(), IoError> {
    loop {
        // SAFETY: each code carries the size of the structure it goes with, and the
        // kernel reads and writes no more than that.
        if unsafe { libc::ioctl(file.as_raw_fd(), code as _, std::ptr::from_mut(value)) } != -1 {
            return Ok(());
        }
        let error = IoError::last_os_error();
        if error.kind() != ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct PictureFormat {
    width: u32,
    height: u32,
    code: u32,
    others: [u32; 9],
}

#[repr(C, align(8))]
#[derive(Clone, Copy)]
struct Format {
    kind: u32,
    padding: u32,
    picture: PictureFormat,
    rest: [u8; 152],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Rate {
    kind: u32,
    capability: u32,
    mode: u32,
    numerator: u32,
    denominator: u32,
    rest: [u32; 46],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Buffers {
    count: u32,
    kind: u32,
    memory: u32,
    capabilities: u32,
    flags: u32,
}

#[repr(C, align(8))]
#[derive(Clone, Copy)]
struct Buffer {
    index: u32,
    kind: u32,
    used: u32,
    flags: u32,
    field: u32,
    padding: u32,
    timestamp: [u64; 2],
    timecode: [u32; 4],
    sequence: u32,
    memory: u32,
    offset: u32,
    offset_high: u32,
    length: u32,
    reserved: [u32; 2],
    tail: u32,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::offset_of;

    /// Against the values a C program prints with the kernel's own header.
    #[test]
    fn the_structures_are_the_kernels() {
        let sizes = (size_of::<Format>(), size_of::<Buffers>(), size_of::<Buffer>(), size_of::<Rate>());
        assert_eq!(sizes, (208, 20, 88, 204));
        assert_eq!(offset_of!(Format, picture), 8);
        let places = (
            offset_of!(Buffer, timestamp),
            offset_of!(Buffer, sequence),
            offset_of!(Buffer, offset),
            offset_of!(Buffer, length),
        );
        assert_eq!(places, (24, 56, 64, 72));
        assert_eq!(
            [SET_FORMAT, REQUEST_BUFFERS, QUERY_BUFFER, QUEUE, DEQUEUE, STREAM_ON, STREAM_OFF, SET_RATE],
            [0xc0d05605, 0xc0145608, 0xc0585609, 0xc058560f, 0xc0585611, 0x40045612, 0x40045613, 0xc0cc5616]
        );
        assert_eq!(MJPEG, 0x47504a4d);
    }

    #[test]
    fn a_missing_dongle_is_named() {
        let dongle = V4l2 { device: "no such thing".into(), width: 1, height: 1 };
        assert!(!dongle.is_present());
        let error = dongle.stream(&mut |_| true).unwrap_err().to_string();
        assert!(error.contains("\"no such thing\" not found"), "{error}");
    }
}
