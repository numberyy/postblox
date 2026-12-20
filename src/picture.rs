//! Pictures from mail, made small enough to show.
//!
//! The sender chose every byte, so the size of a picture is checked before
//! its points are read, and nobody reads one in the daemon.

use std::io::{BufReader, Cursor};
use std::path::{Path, PathBuf};

use image::codecs::jpeg::JpegEncoder;
use image::{DynamicImage, ImageDecoder, ImageError, ImageFormat, ImageReader, Rgb, RgbImage};
use thiserror::Error;

/// Most points on one side of a [`load`]ed picture. Language models make
/// larger pictures smaller, and a terminal seldom has more.
const MAX_SIDE: u32 = 1568;

/// Most memory for the points of the picture in the file. It is enough for
/// the 50 megapixels of a telephone.
const MAX_BYTES: u64 = 256 * 1024 * 1024;

/// Largest PNG for an agent. A photo becomes a JPEG.
const MAX_PNG_BYTES: usize = 512 * 1024;

const JPEG_QUALITY: u8 = 85;

/// Why a picture can not be shown.
#[derive(Debug, Error)]
pub enum PictureError {
    /// The file can not be read.
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    /// The content is wrong, or of a kind that is not built in.
    #[error("picture: {0}")]
    Content(#[from] ImageError),
    /// It needs too much memory.
    #[error("the picture is too large: {0} x {1} points")]
    TooLarge(u32, u32),
    /// The decoder stopped in the middle.
    #[error("the picture could not be read")]
    Defect,
}

/// A picture for an agent.
#[derive(Debug)]
pub struct Encoded {
    /// `image/png` or `image/jpeg`.
    pub content_type: &'static str,
    /// The file.
    pub bytes: Vec<u8>,
}

/// Read a picture on another thread. Returns `None` for a file that is not
/// one. An animation gives its first frame.
///
/// # Errors
///
/// Returns [`PictureError`] when the file is a picture, but not a good one.
pub async fn load(path: PathBuf) -> Result<Option<RgbImage>, PictureError> {
    on_another_thread(move || read(&path)).await
}

/// Read a picture as [`load`] does, and write it as a new file without the
/// hidden data of the old one.
///
/// # Errors
///
/// The same as [`load`].
pub async fn load_encoded(path: PathBuf) -> Result<Option<Encoded>, PictureError> {
    on_another_thread(move || read(&path)?.map(|picture| encode(&picture)).transpose()).await
}

/// A defect in a decoder is a panic, and there it ends nothing else.
async fn on_another_thread<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, PictureError> + Send + 'static,
) -> Result<T, PictureError> {
    let result = tokio::task::spawn_blocking(work).await;
    result.unwrap_or(Err(PictureError::Defect))
}

fn read(path: &Path) -> Result<Option<RgbImage>, PictureError> {
    let file = BufReader::new(std::fs::File::open(path)?);
    let reader = ImageReader::new(file).with_guessed_format()?;
    if reader.format().is_none() {
        return Ok(None);
    }
    let mut decoder = reader.into_decoder()?;
    let (width, height) = decoder.dimensions();
    if decoder.total_bytes() > MAX_BYTES {
        return Err(PictureError::TooLarge(width, height));
    }
    let orientation = decoder.orientation()?;
    let mut picture = DynamicImage::from_decoder(decoder)?;
    if width.max(height) > MAX_SIDE {
        picture = picture.thumbnail(MAX_SIDE, MAX_SIDE);
    }
    picture.apply_orientation(orientation);
    Ok(Some(on_white(&picture)))
}

/// The picture on white paper. The sender of a transparent picture does not
/// expect a dark window behind it.
fn on_white(picture: &DynamicImage) -> RgbImage {
    if !picture.color().has_alpha() {
        return picture.to_rgb8();
    }
    let points = picture.to_rgba8();
    RgbImage::from_fn(points.width(), points.height(), |x, y| {
        let [red, green, blue, alpha] = points.get_pixel(x, y).0.map(u32::from);
        let mix = |color: u32| ((color * alpha + 255 * (255 - alpha)) / 255) as u8;
        Rgb([mix(red), mix(green), mix(blue)])
    })
}

fn encode(picture: &RgbImage) -> Result<Encoded, PictureError> {
    let mut bytes = Vec::new();
    picture.write_to(&mut Cursor::new(&mut bytes), ImageFormat::Png)?;
    let mut content_type = "image/png";
    if bytes.len() > MAX_PNG_BYTES {
        bytes.clear();
        picture.write_with_encoder(JpegEncoder::new_with_quality(&mut bytes, JPEG_QUALITY))?;
        content_type = "image/jpeg";
    }
    Ok(Encoded {
        content_type,
        bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgba, RgbaImage};

    async fn load_bytes(bytes: &[u8]) -> Result<Option<RgbImage>, PictureError> {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), bytes).unwrap();
        load(file.path().into()).await
    }

    fn bytes(picture: &RgbImage, format: ImageFormat) -> Vec<u8> {
        let mut bytes = Cursor::new(Vec::new());
        picture.write_to(&mut bytes, format).unwrap();
        bytes.into_inner()
    }

    fn plain(width: u32, height: u32) -> RgbImage {
        RgbImage::from_pixel(width, height, Rgb([200, 30, 30]))
    }

    #[tokio::test]
    async fn test_load_reads_every_format_whatever_its_name() {
        for format in [
            ImageFormat::Png,
            ImageFormat::Jpeg,
            ImageFormat::Gif,
            ImageFormat::WebP,
        ] {
            let picture = load_bytes(&bytes(&plain(30, 20), format)).await;
            let picture = picture.unwrap().unwrap();
            assert_eq!((picture.width(), picture.height()), (30, 20), "{format:?}");
        }
    }

    #[tokio::test]
    async fn test_load_makes_a_large_picture_smaller_and_keeps_its_shape() {
        let large = bytes(&plain(4 * MAX_SIDE, MAX_SIDE), ImageFormat::Png);
        let picture = load_bytes(&large).await.unwrap().unwrap();
        assert_eq!(
            (picture.width(), picture.height()),
            (MAX_SIDE, MAX_SIDE / 4)
        );
    }

    #[tokio::test]
    async fn test_load_transparent_picture_is_on_white() {
        let clear = RgbaImage::from_fn(3, 1, |x, _| Rgba([0, 0, 0, [0, 51, 255][x as usize]]));
        let mut bytes = Cursor::new(Vec::new());
        clear.write_to(&mut bytes, ImageFormat::Png).unwrap();
        let picture = load_bytes(bytes.get_ref()).await.unwrap().unwrap();
        let points: Vec<u8> = picture.pixels().map(|point| point.0[0]).collect();
        assert_eq!(points, [255, 204, 0]);
    }

    #[tokio::test]
    async fn test_load_other_files_are_no_pictures() {
        for other in [
            "",
            "a",
            "%PDF-1.7",
            "<svg xmlns='http://www.w3.org/2000/svg'/>",
        ] {
            assert!(load_bytes(other.as_bytes()).await.unwrap().is_none());
        }
        let file = tempfile::NamedTempFile::new().unwrap();
        assert!(load_encoded(file.path().into()).await.unwrap().is_none());
        let missing = load("/nowhere/at/all.png".into()).await;
        assert!(matches!(missing, Err(PictureError::Io(_))));
    }

    #[tokio::test]
    async fn test_load_broken_picture_is_an_error() {
        let whole = bytes(&plain(300, 200), ImageFormat::Png);
        for end in [8, 20, whole.len() / 2] {
            assert!(load_bytes(&whole[..end]).await.is_err(), "{end} bytes");
        }
    }

    #[tokio::test]
    async fn test_load_small_file_with_a_huge_picture_is_refused_before_reading() {
        let mut bomb = bytes(&plain(1, 1), ImageFormat::Png);
        // Width and height in the first block, and the checksum of it.
        bomb[16..24].copy_from_slice(&[0, 0, 0xff, 0xff, 0, 0, 0xff, 0xff]);
        let sum = crc32(&bomb[12..29]).to_be_bytes();
        bomb[29..33].copy_from_slice(&sum);
        let refused = load_bytes(&bomb).await;
        assert!(
            matches!(refused, Err(PictureError::TooLarge(65535, 65535))),
            "{refused:?}"
        );
    }

    fn crc32(bytes: &[u8]) -> u32 {
        !bytes.iter().fold(u32::MAX, |sum, byte| {
            (0..8).fold(sum ^ u32::from(*byte), |sum, _| {
                (sum >> 1) ^ (0xEDB8_8320 * (sum & 1))
            })
        })
    }

    #[test]
    fn test_encode_photo_is_a_jpeg_and_a_drawing_stays_a_png() {
        let drawing = encode(&plain(800, 600)).unwrap();
        assert_eq!(drawing.content_type, "image/png");
        let mut seed = 1_u32;
        let noise = RgbImage::from_fn(800, 600, |_, _| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let [a, b, c, _] = seed.to_be_bytes();
            Rgb([a, b, c])
        });
        let photo = encode(&noise).unwrap();
        assert_eq!(photo.content_type, "image/jpeg");
        let shown = image::load_from_memory(&photo.bytes).unwrap();
        assert_eq!((shown.width(), shown.height()), (800, 600));
    }
}
