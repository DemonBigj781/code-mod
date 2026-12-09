use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::LazyLock;

use crate::error::ImageProcessingError;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use code_utils_cache::BlockingLruCache;
use code_utils_cache::sha1_digest;
use image::ColorType;
use image::DynamicImage;
use image::GenericImageView;
use image::ImageDecoder;
use image::ImageEncoder;
use image::ImageFormat;
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::PngEncoder;
use image::imageops::FilterType;
use image::metadata::Orientation;
/// Maximum width used when resizing images before uploading.
pub const MAX_WIDTH: u32 = 2048;
/// Maximum height used when resizing images before uploading.
pub const MAX_HEIGHT: u32 = 768;
/// OpenAI rejects image inputs at or above this many 32-by-32 patches.
pub const MAX_PROVIDER_PATCHES: u64 = 30_000;
/// Edge length of one provider image patch in pixels.
pub const PROVIDER_PATCH_SIZE: u32 = 32;

pub const fn provider_patch_count(width: u32, height: u32) -> u64 {
    let patch_size = PROVIDER_PATCH_SIZE as u64;
    let width_patches = (width as u64).div_ceil(patch_size);
    let height_patches = (height as u64).div_ceil(patch_size);
    width_patches * height_patches
}

const _: () = assert!(provider_patch_count(MAX_WIDTH, MAX_HEIGHT) < MAX_PROVIDER_PATCHES);

pub mod error;

#[derive(Debug, Clone)]
pub struct EncodedImage {
    pub bytes: Vec<u8>,
    pub mime: String,
    pub width: u32,
    pub height: u32,
}

impl EncodedImage {
    pub fn into_data_url(self) -> String {
        let encoded = BASE64_STANDARD.encode(&self.bytes);
        format!("data:{};base64,{}", self.mime, encoded)
    }
}

static IMAGE_CACHE: LazyLock<BlockingLruCache<[u8; 20], EncodedImage>> =
    LazyLock::new(|| BlockingLruCache::new(NonZeroUsize::new(32).unwrap_or(NonZeroUsize::MIN)));

pub fn load_and_resize_to_fit(path: &Path) -> Result<EncodedImage, ImageProcessingError> {
    let path_buf = path.to_path_buf();
    let file_bytes = read_file_bytes(path, &path_buf)?;

    process_image_bytes(file_bytes, path_buf)
}

pub fn load_data_url_and_resize_to_fit(
    data_url: &str,
) -> Result<EncodedImage, ImageProcessingError> {
    let Some((metadata, payload)) = data_url.split_once(',') else {
        return Err(ImageProcessingError::InvalidDataUrl {
            message: "missing payload separator".to_owned(),
        });
    };
    if !metadata.starts_with("data:image/")
        || !metadata
            .split(';')
            .any(|part| part.eq_ignore_ascii_case("base64"))
    {
        return Err(ImageProcessingError::InvalidDataUrl {
            message: "expected a base64-encoded image data URL".to_owned(),
        });
    }

    let file_bytes = BASE64_STANDARD
        .decode(payload)
        .map_err(|source| ImageProcessingError::DataUrlBase64 { source })?;
    process_image_bytes(file_bytes, std::path::PathBuf::from("<data-url>"))
}

fn process_image_bytes(
    file_bytes: Vec<u8>,
    path_buf: std::path::PathBuf,
) -> Result<EncodedImage, ImageProcessingError> {

    let key = sha1_digest(&file_bytes);

    IMAGE_CACHE.get_or_try_insert_with(key, move || {
        let format = match image::guess_format(&file_bytes) {
            Ok(ImageFormat::Png) => Some(ImageFormat::Png),
            Ok(ImageFormat::Jpeg) => Some(ImageFormat::Jpeg),
            _ => None,
        };

        let mut dynamic = image::load_from_memory(&file_bytes).map_err(|source| {
            ImageProcessingError::Decode {
                path: path_buf.clone(),
                source,
            }
        })?;

        // Re-encoding drops EXIF. Apply the camera orientation to pixels
        // before sizing so metadata-free output is already upright.
        let orientation = if format == Some(ImageFormat::Jpeg) {
            image::codecs::jpeg::JpegDecoder::new(std::io::Cursor::new(&file_bytes))
                .and_then(|mut decoder| decoder.orientation())
                .unwrap_or(Orientation::NoTransforms)
        } else {
            Orientation::NoTransforms
        };
        dynamic.apply_orientation(orientation);
        let (width, height) = dynamic.dimensions();

        let encoded = if width <= MAX_WIDTH
            && height <= MAX_HEIGHT
            && provider_patch_count(width, height) < MAX_PROVIDER_PATCHES
        {
            if let Some(format) = format
                && orientation == Orientation::NoTransforms
            {
                let mime = format_to_mime(format);
                EncodedImage {
                    bytes: file_bytes,
                    mime,
                    width,
                    height,
                }
            } else {
                let (bytes, output_format) = encode_image(&dynamic, format.unwrap_or(ImageFormat::Png))?;
                let mime = format_to_mime(output_format);
                EncodedImage {
                    bytes,
                    mime,
                    width,
                    height,
                }
            }
        } else {
            let resized = dynamic.resize(MAX_WIDTH, MAX_HEIGHT, FilterType::Triangle);
            let target_format = format.unwrap_or(ImageFormat::Png);
            let (bytes, output_format) = encode_image(&resized, target_format)?;
            let mime = format_to_mime(output_format);
            EncodedImage {
                bytes,
                mime,
                width: resized.width(),
                height: resized.height(),
            }
        };

        debug_assert!(provider_patch_count(encoded.width, encoded.height) < MAX_PROVIDER_PATCHES);

        Ok(encoded)
    })
}

fn read_file_bytes(path: &Path, path_for_error: &Path) -> Result<Vec<u8>, ImageProcessingError> {
    match tokio::runtime::Handle::try_current() {
        // If we're inside a Tokio runtime, avoid block_on (it panics on worker threads).
        // Use block_in_place and do a standard blocking read safely.
        Ok(_) => tokio::task::block_in_place(|| std::fs::read(path)).map_err(|source| {
            ImageProcessingError::Read {
                path: path_for_error.to_path_buf(),
                source,
            }
        }),
        // Outside a runtime, just read synchronously.
        Err(_) => std::fs::read(path).map_err(|source| ImageProcessingError::Read {
            path: path_for_error.to_path_buf(),
            source,
        }),
    }
}

fn encode_image(
    image: &DynamicImage,
    preferred_format: ImageFormat,
) -> Result<(Vec<u8>, ImageFormat), ImageProcessingError> {
    let target_format = match preferred_format {
        ImageFormat::Jpeg => ImageFormat::Jpeg,
        _ => ImageFormat::Png,
    };

    let mut buffer = Vec::new();

    match target_format {
        ImageFormat::Png => {
            let rgba = image.to_rgba8();
            let encoder = PngEncoder::new(&mut buffer);
            encoder
                .write_image(
                    rgba.as_raw(),
                    image.width(),
                    image.height(),
                    ColorType::Rgba8.into(),
                )
                .map_err(|source| ImageProcessingError::Encode {
                    format: target_format,
                    source,
                })?;
        }
        ImageFormat::Jpeg => {
            let mut encoder = JpegEncoder::new_with_quality(&mut buffer, 85);
            encoder
                .encode_image(image)
                .map_err(|source| ImageProcessingError::Encode {
                    format: target_format,
                    source,
                })?;
        }
        _ => unreachable!("unsupported target_format should have been handled earlier"),
    }

    Ok((buffer, target_format))
}

fn format_to_mime(format: ImageFormat) -> String {
    match format {
        ImageFormat::Jpeg => "image/jpeg".to_owned(),
        _ => "image/png".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::GenericImageView;
    use image::ImageBuffer;
    use image::Rgba;
    use tempfile::NamedTempFile;

    #[tokio::test(flavor = "multi_thread")]
    async fn returns_original_image_when_within_bounds() {
        let temp_file = NamedTempFile::new().expect("temp file");
        let image = ImageBuffer::from_pixel(64, 32, Rgba([10u8, 20, 30, 255]));
        image
            .save_with_format(temp_file.path(), ImageFormat::Png)
            .expect("write png to temp file");

        let original_bytes = std::fs::read(temp_file.path()).expect("read written image");

        let encoded = load_and_resize_to_fit(temp_file.path()).expect("process image");

        assert_eq!(encoded.width, 64);
        assert_eq!(encoded.height, 32);
        assert_eq!(encoded.mime, "image/png");
        assert_eq!(encoded.bytes, original_bytes);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn downscales_large_image() {
        let temp_file = NamedTempFile::new().expect("temp file");
        let image = ImageBuffer::from_pixel(4096, 2048, Rgba([200u8, 10, 10, 255]));
        image
            .save_with_format(temp_file.path(), ImageFormat::Png)
            .expect("write png to temp file");

        let processed = load_and_resize_to_fit(temp_file.path()).expect("process image");

        assert!(processed.width <= MAX_WIDTH);
        assert!(processed.height <= MAX_HEIGHT);

        let loaded =
            image::load_from_memory(&processed.bytes).expect("read resized bytes back into image");
        assert_eq!(loaded.dimensions(), (processed.width, processed.height));
    }

    #[test]
    fn jpeg_resize_preserves_exif_orientation() {
        // TIFF little-endian IFD with Orientation = 6 (90° clockwise).
        let exif = vec![
            b'I', b'I', 42, 0, 8, 0, 0, 0, 1, 0, 0x12, 1, 3, 0, 1, 0, 0, 0,
            6, 0, 0, 0, 0, 0, 0, 0,
        ];
        let width = 2_400;
        let height = 1_200;
        let source = image::RgbImage::from_fn(width, height, |x, _| {
            if x < width / 4 { image::Rgb([240u8, 20, 20]) } else { image::Rgb([20, 20, 240]) }
        });
        let mut jpeg = Vec::new();
        let mut encoder = JpegEncoder::new_with_quality(&mut jpeg, 90);
        encoder.set_exif_metadata(exif).expect("attach EXIF orientation");
        encoder.encode(source.as_raw(), width, height, ColorType::Rgb8.into())
            .expect("encode marked photo");
        let url = format!("data:image/jpeg;base64,{}", BASE64_STANDARD.encode(jpeg));
        let output = load_data_url_and_resize_to_fit(&url).expect("prepare phone photo");
        let pixels = image::load_from_memory(&output.bytes).expect("decode outgoing JPEG").into_rgb8();
        assert_eq!(pixels.dimensions(), (MAX_HEIGHT / 2, MAX_HEIGHT));
        let top = pixels.get_pixel(pixels.width() / 2, pixels.height() / 8).0;
        let bottom = pixels.get_pixel(pixels.width() / 2, pixels.height() * 3 / 4).0;
        assert!(top[0] > 180 && top[2] < 60, "top marker is not red: {top:?}");
        assert!(bottom[2] > 180 && bottom[0] < 60, "lower panel is not blue: {bottom:?}");
        let mut decoder = image::codecs::jpeg::JpegDecoder::new(std::io::Cursor::new(&output.bytes))
            .expect("open outgoing JPEG");
        assert_eq!(image::ImageDecoder::orientation(&mut decoder).unwrap(),
                   image::metadata::Orientation::NoTransforms);
    }

    #[test]
    fn downscales_oversized_data_url_before_upload() {
        let image = image::GrayImage::from_pixel(8000, 4000, image::Luma([160u8]));
        let mut png = Vec::new();
        PngEncoder::new(&mut png)
            .write_image(image.as_raw(), 8000, 4000, ColorType::L8.into())
            .expect("encode source image");
        let data_url = format!(
            "data:image/png;base64,{}",
            BASE64_STANDARD.encode(png)
        );
        let source_patches = provider_patch_count(8000, 4000);
        assert!(
            source_patches >= MAX_PROVIDER_PATCHES,
            "fixture must exceed provider limit"
        );

        let processed = load_data_url_and_resize_to_fit(&data_url)
            .expect("process oversized data URL");
        let processed_patches = provider_patch_count(processed.width, processed.height);

        assert!(processed_patches < MAX_PROVIDER_PATCHES);
        assert!(processed.width <= MAX_WIDTH);
        assert!(processed.height <= MAX_HEIGHT);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn fails_cleanly_for_invalid_images() {
        let temp_file = NamedTempFile::new().expect("temp file");
        std::fs::write(temp_file.path(), b"not an image").expect("write bytes");

        let err = load_and_resize_to_fit(temp_file.path()).expect_err("invalid image should fail");
        match err {
            ImageProcessingError::Decode { .. } => {}
            _ => panic!("unexpected error variant"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn reprocesses_updated_file_contents() {
        {
            IMAGE_CACHE.clear();
        }

        let temp_file = NamedTempFile::new().expect("temp file");
        let first_image = ImageBuffer::from_pixel(32, 16, Rgba([20u8, 120, 220, 255]));
        first_image
            .save_with_format(temp_file.path(), ImageFormat::Png)
            .expect("write initial image");

        let first = load_and_resize_to_fit(temp_file.path()).expect("process first image");

        let second_image = ImageBuffer::from_pixel(96, 48, Rgba([50u8, 60, 70, 255]));
        second_image
            .save_with_format(temp_file.path(), ImageFormat::Png)
            .expect("write updated image");

        let second = load_and_resize_to_fit(temp_file.path()).expect("process updated image");

        assert_eq!(first.width, 32);
        assert_eq!(first.height, 16);
        assert_eq!(second.width, 96);
        assert_eq!(second.height, 48);
        assert_ne!(second.bytes, first.bytes);
    }
}
