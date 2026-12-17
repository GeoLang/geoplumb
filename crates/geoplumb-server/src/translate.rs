use geoplumb::caps::RasterCaps;
use geoplumb::elements::{LinearScale, OutputNodata, Translate, TranslateOptions};
use geoplumb::export::ExportGrid;
use geoplumb::{Bbox, Engine, NodeId, TimeInterval, WindowReq};
use terrano_core::SampleFormat;

pub struct TranslateQuery {
    pub srcwin: Option<String>,
    pub outsize: Option<String>,
    pub bands: Option<Vec<usize>>,
    pub dtype: Option<String>,
    pub scale: Option<String>,
    pub nodata: Option<String>,
}

impl TranslateQuery {
    pub(crate) fn changes_values(&self) -> bool {
        self.bands.is_some()
            || self.dtype.is_some()
            || self.scale.is_some()
            || self.nodata.is_some()
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct SourceImage {
    pub(crate) left: f64,
    pub(crate) top: f64,
    pub(crate) pixel_size: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct PixelWindow {
    pub(crate) column: f64,
    pub(crate) row: f64,
    pub(crate) columns: f64,
    pub(crate) rows: f64,
}

fn numbers(text: &str, count: usize, what: &str) -> Result<Vec<f64>, String> {
    let not_numbers = || format!("{what} {text:?} is not {count} comma separated numbers");
    let parsed = text
        .split(',')
        .map(|part| part.trim().parse::<f64>())
        .collect::<Result<Vec<f64>, _>>()
        .map_err(|_| not_numbers())?;
    if parsed.len() != count || parsed.iter().any(|number| !number.is_finite()) {
        return Err(not_numbers());
    }
    Ok(parsed)
}

pub(crate) fn parse_source_window(text: &str) -> Result<PixelWindow, String> {
    let parsed = numbers(text, 4, "srcwin")?;
    if parsed.iter().any(|number| number.fract() != 0.0) {
        return Err(format!(
            "srcwin {text:?} has a fractional pixel, geoplumb takes whole source pixels"
        ));
    }
    let &[column, row, columns, rows] = parsed.as_slice() else {
        unreachable!("numbers returns four values");
    };
    if columns <= 0.0 || rows <= 0.0 {
        return Err(format!("srcwin {text:?} has no pixels"));
    }
    Ok(PixelWindow {
        column,
        row,
        columns,
        rows,
    })
}

pub(crate) fn projected_window(bbox: &Bbox, image: &SourceImage) -> PixelWindow {
    let size = image.pixel_size;
    // gdal_translate -projwin with nearest resampling widens the window to whole source pixels
    let column = ((bbox.min_x - image.left) / size + 0.001).floor();
    let row = ((image.top - bbox.max_y) / size + 0.001).floor();
    let snapped_left = image.left + column * size;
    let snapped_top = image.top - row * size;
    PixelWindow {
        column,
        row,
        columns: ((bbox.max_x - snapped_left) / size - 0.001).ceil(),
        rows: ((snapped_top - bbox.min_y) / size - 0.001).ceil(),
    }
}

pub(crate) fn bbox_in_cells(bbox: &Bbox, cell_geotransform: &[f64; 6]) -> Result<Bbox, String> {
    let [
        west,
        cell_width,
        row_rotation,
        first_row_y,
        column_rotation,
        row_step,
    ] = *cell_geotransform;
    if row_rotation != 0.0 || column_rotation != 0.0 {
        return Err(
            "the layer's cells are rotated, and --bbox cuts an unrotated grid, as gdal_translate's -projwin does".into(),
        );
    }
    let columns = [bbox.min_x, bbox.max_x].map(|x| (x - west) / cell_width);
    let rows = [bbox.min_y, bbox.max_y].map(|y| (y - first_row_y) / row_step);
    Ok(Bbox::new(
        columns[0].min(columns[1]),
        -rows[0].max(rows[1]),
        columns[0].max(columns[1]),
        -rows[0].min(rows[1]),
    ))
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum OutputSide {
    Pixels(usize),
    Percent(f64),
    KeepAspect,
}

fn parse_side(text: &str, whole: &str) -> Result<OutputSide, String> {
    let invalid = || format!("outsize {whole:?} is not two sizes, each pixels, a percent or 0");
    let text = text.trim();
    if let Some(percent) = text.strip_suffix('%') {
        let percent: f64 = percent.trim().parse().map_err(|_| invalid())?;
        return match percent.is_finite() && percent > 0.0 {
            true => Ok(OutputSide::Percent(percent)),
            false => Err(invalid()),
        };
    }
    match text.parse::<usize>().map_err(|_| invalid())? {
        0 => Ok(OutputSide::KeepAspect),
        pixels => Ok(OutputSide::Pixels(pixels)),
    }
}

pub(crate) fn parse_outsize(text: &str) -> Result<(OutputSide, OutputSide), String> {
    let Some((width, height)) = text.split_once(',') else {
        return Err(format!("outsize {text:?} is not two comma separated sizes"));
    };
    let sides = (parse_side(width, text)?, parse_side(height, text)?);
    if sides == (OutputSide::KeepAspect, OutputSide::KeepAspect) {
        return Err(format!("outsize {text:?} sets neither side"));
    }
    Ok(sides)
}

fn side_pixels(side: OutputSide, window_side: f64) -> Result<f64, String> {
    match side {
        OutputSide::Pixels(pixels) => Ok(pixels as f64),
        // gdal_translate truncates a percent size
        OutputSide::Percent(percent) => match (percent / 100.0 * window_side).trunc() {
            pixels if pixels >= 1.0 => Ok(pixels),
            _ => Err(format!(
                "{percent}% of {window_side} pixels is less than one pixel"
            )),
        },
        OutputSide::KeepAspect => unreachable!("the caller derives a kept aspect side"),
    }
}

pub(crate) fn output_size(
    window: &PixelWindow,
    outsize: Option<(OutputSide, OutputSide)>,
) -> Result<(f64, f64), String> {
    let Some((width, height)) = outsize else {
        return Ok((window.columns, window.rows));
    };
    // gdal_translate rounds a side it derives from the other, keeping the window's aspect
    Ok(match (width, height) {
        (OutputSide::KeepAspect, height) => {
            let rows = side_pixels(height, window.rows)?;
            ((rows * window.columns / window.rows + 0.5).trunc(), rows)
        }
        (width, OutputSide::KeepAspect) => {
            let columns = side_pixels(width, window.columns)?;
            (
                columns,
                (columns * window.rows / window.columns + 0.5).trunc(),
            )
        }
        (width, height) => (
            side_pixels(width, window.columns)?,
            side_pixels(height, window.rows)?,
        ),
    })
}

pub(crate) fn source_grid(
    image: &SourceImage,
    window: &PixelWindow,
    (columns, rows): (f64, f64),
) -> Result<ExportGrid, String> {
    if columns < 1.0 || rows < 1.0 {
        return Err(format!("{columns} x {rows} pixels is an empty output"));
    }
    let pixel_width = image.pixel_size * window.columns / columns;
    let pixel_height = image.pixel_size * window.rows / rows;
    if (pixel_width - pixel_height).abs() > 1e-9 * pixel_width {
        return Err(format!(
            "{columns} x {rows} pixels over a {} x {} pixel window are {pixel_width} by \
             {pixel_height} pixels, and geoplumb writes square pixels",
            window.columns, window.rows
        ));
    }
    Ok(ExportGrid {
        origin_x: image.left + window.column * image.pixel_size,
        origin_y: image.top - window.row * image.pixel_size,
        pixel_size: pixel_width,
        cols: columns as usize,
        rows: rows as usize,
    })
}

pub(crate) struct ScaleRanges {
    pub(crate) source: Option<(f64, f64)>,
    pub(crate) destination: Option<(f64, f64)>,
}

pub(crate) fn parse_scale(text: &str) -> Result<ScaleRanges, String> {
    if text.is_empty() {
        return Ok(ScaleRanges {
            source: None,
            destination: None,
        });
    }
    let count = text.split(',').count();
    if count != 2 && count != 4 {
        return Err(format!(
            "scale {text:?} is not src_min,src_max or src_min,src_max,dst_min,dst_max"
        ));
    }
    let parsed = numbers(text, count, "scale")?;
    Ok(ScaleRanges {
        source: Some((parsed[0], parsed[1])),
        destination: (count == 4).then(|| (parsed[2], parsed[3])),
    })
}

pub(crate) fn parse_nodata(text: Option<&str>) -> Result<OutputNodata, String> {
    match text {
        None => Ok(OutputNodata::Source),
        Some("none") => Ok(OutputNodata::Unset),
        Some(value) => value
            .trim()
            .parse::<f64>()
            .map(|_| OutputNodata::Value(value.trim().to_string()))
            .map_err(|_| format!("nodata {value:?} is neither a number nor none")),
    }
}

pub(crate) fn parse_dtype(text: &str) -> Result<SampleFormat, String> {
    SampleFormat::from_name(text).ok_or_else(|| {
        let names = SampleFormat::ALL.map(SampleFormat::name).join(", ");
        format!("dtype {text:?} is not one of {names}")
    })
}

fn selected_bands(query: &TranslateQuery, caps: &RasterCaps) -> Result<Vec<usize>, String> {
    let Some(bands) = &query.bands else {
        return Ok((0..usize::from(caps.bands)).collect());
    };
    bands
        .iter()
        .map(|&band| match band {
            0 => Err("bands count from 1".to_string()),
            band => Ok(band - 1),
        })
        .collect()
}

const RANGE_STRIP_ROWS: f64 = 512.0;

async fn band_ranges(
    engine: &Engine,
    node: NodeId,
    bands: &[usize],
    time: Option<TimeInterval>,
) -> Result<Vec<(f64, f64)>, String> {
    // gdal_translate -scale with no range takes each band's range over the whole source, not the window
    let extent = engine
        .extent(node)
        .ok_or("the layer has no extent to take a scale range over, give the range")?;
    let pixel_size = engine.grid(node).base_resolution;
    let rows = (extent.height() / pixel_size).round();
    let mut ranges = vec![(f64::INFINITY, f64::NEG_INFINITY); bands.len()];
    let mut first_row = 0.0;
    while first_row < rows {
        let last_row = (first_row + RANGE_STRIP_ROWS).min(rows);
        let bbox = Bbox::new(
            extent.min_x,
            extent.max_y - last_row * pixel_size,
            extent.max_x,
            extent.max_y - first_row * pixel_size,
        );
        let request = WindowReq {
            bbox,
            resolution: pixel_size,
            time,
        };
        let chunk = engine
            .pull(node, request)
            .await
            .map_err(|e| e.to_string())?;
        let strip = chunk.raster().map_err(|e| e.to_string())?;
        for (range, &band) in ranges.iter_mut().zip(bands) {
            let raster = strip.bands.band(band).expect("bands checked").to_raster();
            let raster = raster.map_err(|e| e.to_string())?;
            for &value in raster
                .data()
                .iter()
                .filter(|&&value| !raster.is_nodata(value))
            {
                *range = (range.0.min(value), range.1.max(value));
            }
        }
        first_row = last_row;
    }
    if let Some(index) = ranges.iter().position(|range| range.0 > range.1) {
        return Err(format!(
            "band {} has no valid cell to take a scale range from",
            bands[index] + 1
        ));
    }
    Ok(ranges)
}

pub(crate) async fn layer_translate(
    query: &TranslateQuery,
    engine: &Engine,
    node: NodeId,
    time: Option<TimeInterval>,
) -> Result<Translate, String> {
    let geoplumb::Caps::Raster(caps) = engine.caps(node) else {
        return Err("bands, dtype, scale and nodata apply to a raster layer".into());
    };
    let bands = selected_bands(query, caps)?;
    if let Some(&band) = bands.iter().find(|&&band| band >= usize::from(caps.bands)) {
        return Err(format!(
            "band {} is past the {} bands of the layer",
            band + 1,
            caps.bands
        ));
    }
    let format = query.dtype.as_deref().map(parse_dtype).transpose()?;
    let scales = match query.scale.as_deref().map(parse_scale).transpose()? {
        None => None,
        Some(ranges) => {
            let sources = match ranges.source {
                Some(source) => vec![source; bands.len()],
                None => band_ranges(engine, node, &bands, time).await?,
            };
            let scales = bands
                .iter()
                .zip(sources)
                .map(|(&band, source)| {
                    let output = format.unwrap_or(caps.dtypes.band(band).format());
                    LinearScale::between(source, ranges.destination, output)
                        .map_err(|e| e.to_string())
                })
                .collect::<Result<Vec<_>, String>>()?;
            Some(scales)
        }
    };
    let options = TranslateOptions {
        bands,
        format,
        scales,
        nodata: parse_nodata(query.nodata.as_deref())?,
    };
    Translate::new(caps, options).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image() -> SourceImage {
        SourceImage {
            left: 7.0,
            top: 47.0,
            pixel_size: 0.25,
        }
    }

    #[test]
    fn a_projected_window_widens_to_whole_source_pixels() {
        let bbox = Bbox::new(7.3, 46.1, 7.6, 46.5);
        let window = projected_window(&bbox, &image());
        // 7.3 is in column 1, 46.5 in row 2, and 7.6 and 46.1 reach into columns 2 and rows 3
        assert_eq!(
            window,
            PixelWindow {
                column: 1.0,
                row: 2.0,
                columns: 2.0,
                rows: 2.0
            }
        );
        let on_edges = Bbox::new(7.25, 46.25, 7.75, 46.5);
        let window = projected_window(&on_edges, &image());
        assert_eq!(
            (window.column, window.columns, window.rows),
            (1.0, 2.0, 1.0)
        );
    }

    #[test]
    fn outsize_truncates_percents_and_rounds_a_kept_aspect() {
        let window = PixelWindow {
            column: 0.0,
            row: 0.0,
            columns: 3601.0,
            rows: 1801.0,
        };
        let percent = parse_outsize("50%,50%").expect("two sides");
        assert_eq!(output_size(&window, Some(percent)), Ok((1800.0, 900.0)));
        let kept = parse_outsize("1000,0").expect("two sides");
        assert_eq!(output_size(&window, Some(kept)), Ok((1000.0, 500.0)));
        assert!(parse_outsize("0,0").is_err());
        assert!(parse_outsize("-5,10").is_err());
    }

    #[test]
    fn source_grid_refuses_pixels_that_are_not_square() {
        let window = PixelWindow {
            column: 4.0,
            row: 2.0,
            columns: 100.0,
            rows: 50.0,
        };
        let grid = source_grid(&image(), &window, (50.0, 25.0)).expect("square pixels");
        assert_eq!(
            (grid.origin_x, grid.origin_y, grid.pixel_size),
            (8.0, 46.5, 0.5)
        );
        assert_eq!((grid.cols, grid.rows), (50, 25));
        assert!(source_grid(&image(), &window, (50.0, 50.0)).is_err());
    }

    #[test]
    fn scale_takes_no_range_a_source_range_or_both() {
        let automatic = parse_scale("").expect("no range");
        assert_eq!((automatic.source, automatic.destination), (None, None));
        let source = parse_scale("0,1000").expect("a source range");
        assert_eq!(
            (source.source, source.destination),
            (Some((0.0, 1000.0)), None)
        );
        let both = parse_scale("-1,1,0,255").expect("both ranges");
        assert_eq!(both.destination, Some((0.0, 255.0)));
        assert!(parse_scale("1,2,3").is_err());
    }

    #[test]
    fn srcwin_takes_whole_pixels() {
        let window = parse_source_window("-10,20,30,40").expect("a window");
        assert_eq!((window.column, window.row), (-10.0, 20.0));
        assert!(parse_source_window("1.5,0,10,10").is_err());
        assert!(parse_source_window("0,0,0,10").is_err());
    }
}
