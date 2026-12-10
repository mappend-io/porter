//! Imagery sources decoded to RGB, in whichever format they're stored: JPEG,
//! WebP or PNG, told apart by their bytes rather than their names, since a
//! layer's packages and its base globe can store different ones

use anyhow::{Context, Result, bail};
use glam::U8Vec3;
use std::io::Cursor;

/// An image's width, height and RGB pixels, row by row. Alpha is dropped:
/// imagery sources are opaque.
pub struct RgbImage {
    pub width: u32,
    pub height: u32,
    pub data: Vec<U8Vec3>,
}

pub fn decode_imagery(bytes: &[u8]) -> Result<RgbImage> {
    if bytes.starts_with(b"\xff\xd8\xff") {
        decode_jpeg(bytes)
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        decode_webp(bytes)
    } else if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        decode_png(bytes)
    } else {
        bail!("Imagery is not JPEG, WebP or PNG")
    }
}

fn decode_jpeg(bytes: &[u8]) -> Result<RgbImage> {
    use zune_core::bytestream::ZCursor;
    use zune_core::colorspace::ColorSpace;
    use zune_core::options::DecoderOptions;
    use zune_jpeg::JpegDecoder;
    let options = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::RGB);
    let mut decoder = JpegDecoder::new_with_options(ZCursor::new(bytes), options);
    let pixels = decoder.decode()?;
    let info = decoder.info().context("No JPEG info after decode")?;
    Ok(RgbImage {
        width: info.width.into(),
        height: info.height.into(),
        data: rgb_pixels(pixels),
    })
}

fn decode_webp(bytes: &[u8]) -> Result<RgbImage> {
    let mut decoder = image_webp::WebPDecoder::new(Cursor::new(bytes))?;
    let (width, height) = decoder.dimensions();
    let mut pixels = vec![
        0u8;
        decoder
            .output_buffer_size()
            .context("WebP image is too large")?
    ];
    decoder.read_image(&mut pixels)?;
    let data = if decoder.has_alpha() {
        pixels
            .as_chunks::<4>()
            .0
            .iter()
            .map(|rgba| glam::u8vec3(rgba[0], rgba[1], rgba[2]))
            .collect()
    } else {
        rgb_pixels(pixels)
    };
    Ok(RgbImage {
        width,
        height,
        data,
    })
}

fn decode_png(bytes: &[u8]) -> Result<RgbImage> {
    let mut decoder = png::Decoder::new(Cursor::new(bytes));
    // Palettes and low bit depths to 8-bit channels
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info()?;
    let mut pixels = vec![
        0u8;
        reader
            .output_buffer_size()
            .context("PNG image is too large")?
    ];
    let frame = reader.next_frame(&mut pixels)?;
    pixels.truncate(frame.buffer_size());
    let data = match frame.color_type {
        png::ColorType::Rgb => rgb_pixels(pixels),
        png::ColorType::Rgba => pixels
            .as_chunks::<4>()
            .0
            .iter()
            .map(|p| glam::u8vec3(p[0], p[1], p[2]))
            .collect(),
        png::ColorType::Grayscale => pixels.iter().map(|&g| glam::u8vec3(g, g, g)).collect(),
        png::ColorType::GrayscaleAlpha => pixels
            .as_chunks::<2>()
            .0
            .iter()
            .map(|p| glam::u8vec3(p[0], p[0], p[0]))
            .collect(),
        png::ColorType::Indexed => bail!("PNG palette was not expanded"),
    };
    Ok(RgbImage {
        width: frame.width,
        height: frame.height,
        data,
    })
}

/// RGB bytes as pixels, reinterpreted in place, copying only if they can't be
fn rgb_pixels(pixels: Vec<u8>) -> Vec<U8Vec3> {
    bytemuck::allocation::try_cast_vec(pixels).unwrap_or_else(|(_, pixels)| {
        pixels
            .as_chunks::<3>()
            .0
            .iter()
            .map(|rgb| glam::u8vec3(rgb[0], rgb[1], rgb[2]))
            .collect()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // A 2x1 image: red, then blue
    const PIXELS: [u8; 6] = [255, 0, 0, 0, 0, 255];

    fn assert_pixels(image: &RgbImage) {
        assert_eq!((image.width, image.height), (2, 1));
        assert_eq!(
            image.data,
            [glam::u8vec3(255, 0, 0), glam::u8vec3(0, 0, 255)]
        );
    }

    #[test]
    fn imagery_decodes_from_webp_png_and_jpeg() {
        let mut webp = vec![];
        image_webp::WebPEncoder::new(&mut webp)
            .encode(&PIXELS, 2, 1, image_webp::ColorType::Rgb8)
            .unwrap();
        assert_pixels(&decode_imagery(&webp).unwrap());

        let mut png = vec![];
        {
            let mut encoder = png::Encoder::new(&mut png, 2, 1);
            encoder.set_color(png::ColorType::Rgb);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().unwrap();
            writer.write_image_data(&PIXELS).unwrap();
        }
        assert_pixels(&decode_imagery(&png).unwrap());

        // Lossy: near the colors
        let mut jpeg = vec![];
        jpeg_encoder::Encoder::new(&mut jpeg, 100)
            .encode(&PIXELS, 2, 1, jpeg_encoder::ColorType::Rgb)
            .unwrap();
        let image = decode_imagery(&jpeg).unwrap();
        assert_eq!((image.width, image.height), (2, 1));
        assert!(image.data[0].x > 200 && image.data[1].z > 200);

        assert!(decode_imagery(b"GIF89a").is_err());
    }
}
