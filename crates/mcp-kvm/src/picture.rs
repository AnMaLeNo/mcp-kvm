//! Pictures of the screen: reading what the dongle sends, comparing, scaling, writing.
use fast_image_resize::images::{Image, ImageRef};
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};
use zune_core::bytestream::ZCursor;
use zune_core::colorspace::ColorSpace;
use zune_core::options::{DecoderOptions, JpegScale};
use zune_jpeg::JpegDecoder;

use crate::{Error, Result};

/// `CHANNELS` bytes per pixel, rows one after the other.
#[derive(Clone, PartialEq, Eq)]
pub struct Picture<const CHANNELS: usize> {
    pub width: usize,
    pub height: usize,
    pub pixels: Vec<u8>,
}

pub type Rgb = Picture<3>;
/// Brightness only.
pub type Gray = Picture<1>;

/// A rectangle, in pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Area {
    pub x: usize,
    pub y: usize,
    pub width: usize,
    pub height: usize,
}

impl<const CHANNELS: usize> std::fmt::Debug for Picture<CHANNELS> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}x{}", self.width, self.height)
    }
}

impl<const CHANNELS: usize> Picture<CHANNELS> {
    pub fn new(width: usize, height: usize) -> Self {
        Self { width, height, pixels: vec![0; width * height * CHANNELS] }
    }

    pub fn row(&self, y: usize) -> &[u8] {
        &self.pixels[y * self.width * CHANNELS..][..self.width * CHANNELS]
    }

    /// The same picture, or an area of it, at another size.
    pub fn scaled(&self, area: Option<Area>, width: usize, height: usize) -> Self {
        let whole = Area { x: 0, y: 0, width: self.width, height: self.height };
        let area = area.unwrap_or(whole);
        if area == whole && (width, height) == (self.width, self.height) {
            return self.clone();
        }
        let kind = if CHANNELS == 1 { PixelType::U8 } else { PixelType::U8x3 };
        let mut scaled = Self::new(width, height);
        let from = ImageRef::new(self.width as u32, self.height as u32, &self.pixels, kind).expect("rows are whole");
        let mut to =
            Image::from_slice_u8(width as u32, height as u32, &mut scaled.pixels, kind).expect("rows are whole");
        let options = ResizeOptions::new()
            .crop(area.x as f64, area.y as f64, area.width as f64, area.height as f64)
            .resize_alg(ResizeAlg::Convolution(FilterType::Lanczos3));
        Resizer::new().resize(&from, &mut to, &options).expect("the area is inside the picture");
        scaled
    }
}

impl Gray {
    /// Mean difference with a picture of the same size, from 0 to 255.
    pub fn difference(&self, other: &Self) -> f32 {
        debug_assert_eq!((self.width, self.height), (other.width, other.height));
        let sum: u64 = self.pixels.iter().zip(&other.pixels).map(|(a, b)| u64::from(a.abs_diff(*b))).sum();
        sum as f32 / self.pixels.len().max(1) as f32
    }

    /// True if no pixel is brighter than a dark grey: a target whose display is
    /// asleep comes out as an even level of 7. One lit pixel is enough to say no,
    /// so a lone cursor on a black console counts as a picture.
    pub fn is_black(&self) -> bool {
        self.pixels.iter().all(|level| *level <= 24)
    }
}

impl Rgb {
    pub fn gray(&self) -> Gray {
        let level = |p: &[u8; 3]| ((u32::from(p[0]) * 77 + u32::from(p[1]) * 150 + u32::from(p[2]) * 29) >> 8) as u8;
        Gray {
            width: self.width,
            height: self.height,
            pixels: self.pixels.as_chunks::<3>().0.iter().map(level).collect(),
        }
    }

    pub fn to_jpeg(&self, quality: u8) -> Result<Vec<u8>> {
        let mut file = Vec::new();
        jpeg_encoder::Encoder::new(&mut file, quality)
            .encode(&self.pixels, self.width as u16, self.height as u16, jpeg_encoder::ColorType::Rgb)
            .map_err(|e| Error::Screen(format!("cannot write the picture: {e}")))?;
        Ok(file)
    }

    pub fn to_png(&self) -> Result<Vec<u8>> {
        let mut file = Vec::new();
        let mut encoder = png::Encoder::new(&mut file, self.width as u32, self.height as u32);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        encoder
            .write_header()
            .and_then(|mut writer| writer.write_image_data(&self.pixels))
            .map_err(|e| Error::Screen(format!("cannot write the picture: {e}")))?;
        Ok(file)
    }
}

/// How much of a JPEG to read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Detail {
    Full,
    /// An eighth of the width and height: enough to tell whether the screen
    /// changed, for a fraction of the time.
    Eighth,
}

/// Reads a JPEG. None if it is damaged: a dongle sends some now and then.
pub fn read_jpeg<const CHANNELS: usize>(file: &[u8], detail: Detail) -> Option<Picture<CHANNELS>> {
    let color = if CHANNELS == 1 { ColorSpace::Luma } else { ColorSpace::RGB };
    let options = DecoderOptions::new_fast()
        .set_strict_mode(true)
        .set_max_width(8192)
        .set_max_height(8192)
        .jpeg_set_out_colorspace(color)
        .jpeg_set_scale((detail == Detail::Eighth).then_some(JpegScale::Eighth));
    let mut decoder = JpegDecoder::new_with_options(ZCursor::new(file), options);
    let pixels = decoder.decode().ok()?;
    let (width, height) = decoder.output_dimensions()?;
    (pixels.len() == width * height * CHANNELS).then_some(Picture { width, height, pixels })
}

/// True for a JPEG that holds a picture and was received to its end. Every other
/// packet of the dongle is an empty one: a start and an end.
pub fn is_whole_jpeg(file: &[u8]) -> bool {
    let end = file.iter().rposition(|b| *b != 0).map_or(0, |last| last + 1);
    file.starts_with(&[0xff, 0xd8, 0xff]) && end > 200 && file[..end].ends_with(&[0xff, 0xd9])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gradient(width: usize, height: usize) -> Rgb {
        let mut picture = Rgb::new(width, height);
        for (i, pixel) in picture.pixels.as_chunks_mut::<3>().0.iter_mut().enumerate() {
            let (x, y) = (i % width, i / width);
            pixel.copy_from_slice(&[(x * 255 / width) as u8, (y * 255 / height) as u8, 128]);
        }
        picture
    }

    #[test]
    fn a_picture_written_is_read_back() {
        let picture = gradient(640, 360);
        let file = picture.to_jpeg(92).unwrap();
        assert!(is_whole_jpeg(&file));
        let back = read_jpeg::<3>(&file, Detail::Full).unwrap();
        assert_eq!((back.width, back.height), (640, 360));
        assert!(back.gray().difference(&picture.gray()) < 2.0);
        let levels = read_jpeg::<1>(&file, Detail::Full).unwrap();
        assert!(levels.difference(&picture.gray()) < 2.0);
        let small = read_jpeg::<1>(&file, Detail::Eighth).unwrap();
        assert_eq!((small.width, small.height), (80, 45));
        assert!(small.difference(&picture.gray().scaled(None, 80, 45)) < 3.0);
        assert!(picture.to_png().unwrap().starts_with(b"\x89PNG"));
    }

    #[test]
    fn a_damaged_picture_is_refused() {
        let file = gradient(640, 360).to_jpeg(92).unwrap();
        assert!(!is_whole_jpeg(&[0xff, 0xd8, 0xff, 0xd9]), "the dongle's empty packet");
        assert!(!is_whole_jpeg(&file[..file.len() / 2]));
        let mut padded = file.clone();
        padded.extend([0; 40]);
        assert!(is_whole_jpeg(&padded));
        let mut cut = file[..file.len() / 2].to_vec();
        cut.extend([0xff, 0xd9]);
        assert!(read_jpeg::<3>(&cut, Detail::Full).is_none());
    }

    #[test]
    fn an_area_is_cut_at_its_place() {
        let picture = gradient(100, 100);
        let cut = picture.scaled(Some(Area { x: 50, y: 20, width: 10, height: 10 }), 10, 10);
        assert_eq!(&cut.pixels[..3], &picture.row(20)[150..153]);
    }

    #[test]
    fn black_means_nothing_lit() {
        let mut gray = Gray::new(100, 50);
        gray.pixels.fill(7);
        assert!(gray.is_black());
        gray.pixels[1234] = 200;
        assert!(!gray.is_black());
    }
}
