use std::io::Cursor;

use image::{DynamicImage, RgbaImage, metadata::Orientation};
use png::{ColorType, DecodingError, Transformations};

use crate::{LibraryError, Result};

const INVALID: LibraryError = LibraryError::CoverInput("invalid_image");
const HUGE: LibraryError = LibraryError::CoverInput("image_too_large");

fn decode_error(error: DecodingError) -> LibraryError {
    match error {
        DecodingError::LimitsExceeded => HUGE,
        _ => INVALID,
    }
}

/// For a large sequential PNG, average blocks while decompressing scanlines.
/// Only one row and a reduced RGBA image are held, even for 16-bit source data.
pub(super) fn decode_large(data: &[u8], max_dimension: u32) -> Result<Option<DynamicImage>> {
    let mut decoder = png::Decoder::new_with_limits(
        Cursor::new(data),
        png::Limits {
            bytes: 16 * 1024 * 1024,
        },
    );
    decoder.set_transformations(Transformations::normalize_to_color8());
    let info = decoder.read_header_info().map_err(decode_error)?;
    let (width, height) = (info.width, info.height);
    if width.max(height) > max_dimension || u64::from(width) * u64::from(height) > 50_000_000 {
        return Err(HUGE);
    }
    if width.max(height) <= 1024 || info.interlaced {
        return Ok(None);
    }
    let mut reader = decoder.read_info().map_err(decode_error)?;
    if reader.info().animation_control.is_some() {
        return Err(INVALID);
    }
    let (color, _) = reader.output_color_type();
    let channels = color.samples();
    if color == ColorType::Indexed {
        return Err(INVALID);
    }
    let longest = width.max(height);
    let scaled = |edge: u32| (edge * 1024 / longest).max(1);
    let (out_width, out_height) = (scaled(width), scaled(height));
    let mut out = RgbaImage::new(out_width, out_height);
    let mut sums = vec![[0u64; 5]; out_width as usize];
    let mut ranges = (0..=out_width)
        .map(|x| (x * width / out_width) as usize)
        .collect::<Vec<_>>();
    // Include every source column, including the last one for a fractional ratio.
    ranges[out_width as usize] = width as usize;
    let mut y = 0;
    for dst_y in 0..out_height {
        sums.fill([0; 5]);
        let end = (dst_y + 1) * height / out_height;
        while y < end {
            let row = reader.next_row().map_err(decode_error)?.ok_or(INVALID)?;
            for (bucket, columns) in sums.iter_mut().zip(ranges.windows(2)) {
                let pixels = &row.data()[columns[0] * channels..columns[1] * channels];
                for pixel in pixels.chunks_exact(channels) {
                    let (r, g, b, a) = match *pixel {
                        [v] => (v, v, v, 255),
                        [v, a] => (v, v, v, a),
                        [r, g, b] => (r, g, b, 255),
                        [r, g, b, a] => (r, g, b, a),
                        _ => return Err(INVALID),
                    };
                    let alpha = u64::from(a);
                    bucket[0] += u64::from(r) * alpha;
                    bucket[1] += u64::from(g) * alpha;
                    bucket[2] += u64::from(b) * alpha;
                    bucket[3] += alpha;
                    bucket[4] += 1;
                }
            }
            y += 1;
        }
        for (x, &[r, g, b, alpha, count]) in sums.iter().enumerate() {
            let div = alpha.max(1);
            out.put_pixel(
                x as u32,
                dst_y,
                image::Rgba([
                    (r / div) as u8,
                    (g / div) as u8,
                    (b / div) as u8,
                    (alpha / count) as u8,
                ]),
            );
        }
    }
    // Consume trailing chunks and require the complete datastream.
    reader.finish().map_err(decode_error)?;
    let mut image = DynamicImage::ImageRgba8(out);
    if let Some(exif) = reader.info().exif_metadata.as_deref()
        && let Some(orientation) = Orientation::from_exif_chunk(exif)
    {
        image.apply_orientation(orientation);
    }
    Ok(Some(image))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::borrow::Cow;

    fn png(width: u32, height: u32, exif: Option<Vec<u8>>, animated: bool) -> Vec<u8> {
        let mut bytes = Vec::new();
        let mut info = png::Info::with_size(width, height);
        info.color_type = ColorType::Grayscale;
        info.exif_metadata = exif.map(Cow::Owned);
        let mut encoder = png::Encoder::with_info(&mut bytes, info).unwrap();
        if animated {
            encoder.set_animated(1, 0).unwrap();
        }
        let mut writer = encoder.write_header().unwrap();
        let row = vec![191; width as usize];
        let mut stream = writer.stream_writer().unwrap();
        for _ in 0..height {
            std::io::Write::write_all(&mut stream, &row).unwrap();
        }
        stream.finish().unwrap();
        writer.finish().unwrap();
        bytes
    }

    #[test]
    fn large_png_is_reduced_while_decoding_and_oriented() {
        let exif = b"II\x2a\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0\x06\0\0\0\0\0\0\0";
        let bytes = png(2048, 1024, Some(exif.to_vec()), false);
        let (dimensions, variants) = super::super::prepare_custom_artist_image(&bytes).unwrap();
        assert_eq!(dimensions, (512, 1024));
        let stored = image::load_from_memory(&variants[3].data).unwrap();
        assert_eq!((stored.width(), stored.height()), dimensions);
        assert!(super::super::prepare_custom_artist_image(&bytes[..bytes.len() - 13]).is_err());
    }

    #[test]
    fn huge_and_animated_inputs_are_rejected() {
        let mut header = Vec::new();
        let writer = png::Encoder::new(&mut header, 7500, 7500)
            .write_header()
            .unwrap();
        drop(writer);
        assert!(matches!(
            super::super::prepare_custom_artist_image(&header),
            Err(LibraryError::CoverInput("image_too_large"))
        ));
        assert!(matches!(
            super::super::prepare_custom_artist_image(&png(1030, 1, None, true)),
            Err(LibraryError::CoverInput("invalid_image"))
        ));
        let oversized = vec![0; (20 << 20) + 1];
        assert!(matches!(
            super::super::prepare_custom_artist_image(&oversized),
            Err(LibraryError::CoverInput("image_too_large"))
        ));
    }
}
