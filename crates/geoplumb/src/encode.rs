use std::io::Cursor;

use crate::bands::finite_value;
use crate::caps::Dtype;
use crate::chunk::RasterChunk;
use crate::elements::ColorRelief;
use crate::error::{Error, Result};
use terrano_core::{
    CogParams, Compression, Predictor, TypedBand, typed_tile_bytes, write_cog_tiles,
};

fn encoded_png(
    chunk: &RasterChunk,
    color: png::ColorType,
    depth: png::BitDepth,
    palette: Option<Vec<u8>>,
    pixels: &[u8],
) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, chunk.width() as u32, chunk.height() as u32);
        enc.set_color(color);
        enc.set_depth(depth);
        if let Some(palette) = palette {
            enc.set_palette(palette);
        }
        let mut writer = enc
            .write_header()
            .map_err(|e| Error::Source(format!("png header: {e}")))?;
        writer
            .write_image_data(pixels)
            .map_err(|e| Error::Source(format!("png data: {e}")))?;
    }
    Ok(out)
}

fn first_band(chunk: &RasterChunk) -> Result<&TypedBand> {
    chunk
        .bands
        .band(0)
        .ok_or(Error::Source("empty chunk".into()))
}

pub fn png_gray(chunk: &RasterChunk, min: f64, max: f64) -> Result<Vec<u8>> {
    let band = first_band(chunk)?;
    let (w, h) = (chunk.width(), chunk.height());
    let mut pixels = Vec::with_capacity(w * h * 2);
    let span = (max - min).max(f64::EPSILON);
    for index in 0..w * h {
        match finite_value(band, index) {
            None => pixels.extend_from_slice(&[0, 0]),
            Some(v) => {
                let g = (((v - min) / span).clamp(0.0, 1.0) * 255.0).round() as u8;
                pixels.extend_from_slice(&[g, 255]);
            }
        }
    }
    encoded_png(
        chunk,
        png::ColorType::GrayscaleAlpha,
        png::BitDepth::Eight,
        None,
        &pixels,
    )
}

pub fn png_color_relief(chunk: &RasterChunk, relief: &ColorRelief) -> Result<Vec<u8>> {
    let pixels = relief.rgba(first_band(chunk)?)?;
    encoded_png(
        chunk,
        png::ColorType::Rgba,
        png::BitDepth::Eight,
        None,
        pixels.as_flattened(),
    )
}

fn interleaved_u8(chunk: &RasterChunk, image: &str) -> Result<Vec<u8>> {
    let channels = chunk
        .bands
        .bands()
        .iter()
        .map(|band| match band {
            TypedBand::U8 { samples, .. } => Ok(samples.values()),
            other => Err(Error::InvalidGraph(format!(
                "{image} takes u8 bands, got {}",
                other.format().name()
            ))),
        })
        .collect::<Result<Vec<&[u8]>>>()?;
    Ok((0..chunk.width() * chunk.height())
        .flat_map(|index| channels.iter().map(move |channel| channel[index]))
        .collect())
}

pub fn png_rgba(chunk: &RasterChunk) -> Result<Vec<u8>> {
    let pixels = interleaved_u8(chunk, "an rgba png")?;
    let bands = chunk.bands.bands().len();
    if bands != 4 {
        return Err(Error::InvalidGraph(format!(
            "an rgba png takes four bands, got {bands}"
        )));
    }
    encoded_png(
        chunk,
        png::ColorType::Rgba,
        png::BitDepth::Eight,
        None,
        &pixels,
    )
}

pub fn png_image(chunk: &RasterChunk, palette: Option<&[[u16; 3]]>) -> Result<Vec<u8>> {
    let bands = chunk.bands.bands();
    let color = match bands.len() {
        1 if palette.is_some() => png::ColorType::Indexed,
        1 => png::ColorType::Grayscale,
        2 => png::ColorType::GrayscaleAlpha,
        3 => png::ColorType::Rgb,
        4 => png::ColorType::Rgba,
        count => {
            return Err(Error::InvalidGraph(format!(
                "a png takes one to four bands, got {count}"
            )));
        }
    };
    let u16_channels: Option<Vec<&[u16]>> = bands
        .iter()
        .map(|band| match band {
            TypedBand::U16 { samples, .. } => Some(samples.values()),
            _ => None,
        })
        .collect();
    let Some(channels) = u16_channels else {
        // tiff ColorMap entries run to 65535 and png PLTE entries to 255
        let palette = palette.map(|palette| {
            palette
                .iter()
                .flat_map(|entry| entry.map(|channel| (channel / 257) as u8))
                .collect()
        });
        let pixels = interleaved_u8(chunk, "a png")?;
        return encoded_png(chunk, color, png::BitDepth::Eight, palette, &pixels);
    };
    if palette.is_some() {
        return Err(Error::InvalidGraph(
            "a png palette indexes u8 samples, this band is u16".into(),
        ));
    }
    // png stores 16 bit samples big-endian
    let pixels: Vec<u8> = (0..chunk.width() * chunk.height())
        .flat_map(|index| {
            channels
                .iter()
                .flat_map(move |channel| channel[index].to_be_bytes())
        })
        .collect();
    encoded_png(chunk, color, png::BitDepth::Sixteen, None, &pixels)
}

pub fn jpeg_image(chunk: &RasterChunk) -> Result<Vec<u8>> {
    let pixels = interleaved_u8(chunk, "a jpeg")?;
    let (format, subsampling) = match chunk.bands.bands().len() {
        1 => (turbojpeg::PixelFormat::GRAY, turbojpeg::Subsamp::Gray),
        // libjpeg's defaults, which gdal's JPEG driver keeps, subsample chroma 2 by 2
        3 => (turbojpeg::PixelFormat::RGB, turbojpeg::Subsamp::Sub2x2),
        count => {
            return Err(Error::InvalidGraph(format!(
                "a jpeg takes one or three bands, got {count}"
            )));
        }
    };
    let image = turbojpeg::Image {
        pixels: pixels.as_slice(),
        width: chunk.width(),
        pitch: chunk.width() * format.size(),
        height: chunk.height(),
        format,
    };
    // gdal's JPEG driver writes QUALITY=75 by default
    let jpeg = turbojpeg::compress(image, 75, subsampling)
        .map_err(|e| Error::Write(format!("jpeg: {e}")))?;
    Ok(jpeg.to_vec())
}

#[cfg(not(feature = "webp"))]
pub fn webp_image(_chunk: &RasterChunk) -> Result<Vec<u8>> {
    Err(Error::InvalidGraph(
        "this geoplumb is built without the webp feature, so it writes no .webp".into(),
    ))
}

#[cfg(feature = "webp")]
pub fn webp_image(chunk: &RasterChunk) -> Result<Vec<u8>> {
    let pixels = interleaved_u8(chunk, "a webp")?;
    let encode = match chunk.bands.bands().len() {
        3 => libwebp_sys::WebPEncodeRGB,
        4 => libwebp_sys::WebPEncodeRGBA,
        count => {
            return Err(Error::InvalidGraph(format!(
                "a webp takes three or four bands, got {count}"
            )));
        }
    };
    let bands = chunk.bands.bands().len();
    let (width, height) = (chunk.width() as i32, chunk.height() as i32);
    let mut output = std::ptr::null_mut();
    // gdal's WEBP driver writes lossy QUALITY=75 through this libwebp call by default
    let written = unsafe {
        encode(
            pixels.as_ptr(),
            width,
            height,
            width * bands as i32,
            75.0,
            &mut output,
        )
    };
    if written == 0 {
        return Err(Error::Write(format!(
            "libwebp encodes no {width} x {height} image, its sides stop at 16383"
        )));
    }
    // libwebp allocates output, and only WebPFree may free it
    let image = unsafe {
        let image = std::slice::from_raw_parts(output, written).to_vec();
        libwebp_sys::WebPFree(output.cast());
        image
    };
    Ok(image)
}

pub fn geotiff(chunk: &RasterChunk, palette: Option<&[[u16; 3]]>) -> Result<Vec<u8>> {
    let bands = chunk.bands.bands();
    let first = Dtype::of(&bands[0]);
    let one_dtype = bands.iter().all(|band| Dtype::of(band) == first);
    // a tiff has one sample format and one nodata value for every band
    let dtype = if one_dtype { first } else { Dtype::F64 };
    let bands: Vec<TypedBand> = match dtype {
        Dtype::F64 => chunk
            .bands
            .clone()
            .into_rasters()
            .into_iter()
            .map(TypedBand::F64)
            .collect(),
        _ => bands.to_vec(),
    };
    let (width, height) = (chunk.width(), chunk.height());
    let params = CogParams {
        // tiff 6.0 tile sides are multiples of 16
        tile_width: width.next_multiple_of(16) as u32,
        tile_height: height.next_multiple_of(16) as u32,
        overview_levels: 0,
        geo_keys: chunk.crs.geo_keys()?,
        origin_x: chunk.bbox.min_x,
        origin_y: chunk.bbox.max_y,
        pixel_width: chunk.resolution,
        pixel_height: chunk.resolution,
        compression: Compression::None,
        predictor: Predictor::None,
        striped: false,
        format: dtype.format(),
        nodata: dtype.integer_nodata(),
        palette: palette.map(<[[u16; 3]]>::to_vec),
    };
    let mut out = Cursor::new(Vec::new());
    write_cog_tiles(
        width,
        height,
        bands.len(),
        &params,
        |_, tile_col, tile_row| typed_tile_bytes(&bands, tile_col, tile_row, &params),
        &mut out,
    )?;
    Ok(out.into_inner())
}
