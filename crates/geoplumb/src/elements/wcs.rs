use std::ops::Range;
use std::sync::Arc;

use futures::future::BoxFuture;
use projicio_core::iso19111;
use reqwest::Url;
use terrano_core::{CogReader, Georeferencing, Nodata};

use crate::bands::{RasterBands, absent_band};
use crate::caps::{
    BandDtypes, BandKinds, CapsPattern, CapsSet, Constraint, Crs, Dtype, RasterPattern, ResRange,
    SetField, ValueKind,
};
use crate::chunk::{Chunk, RasterChunk};
use crate::element::Source;
use crate::elements::RemoteRange;
use crate::elements::cog::{LevelSampling, cog_dtype, read_window};
use crate::elements::square_grid::{StoredRaster, served_grid, square_pixel_grid};
use crate::elements::stored_grid::MOST_CELLS_PER_READ;
use crate::elements::wmts::{capabilities_crs, numbers, swaps_axes};
use crate::elements::xml::{Element, parse_xml};
use crate::error::{Error, Result};
use crate::window::{Bbox, GridSpec, WindowReq};

const CHUNK_PX: u32 = 512;
const MOST_DOCUMENT_BYTES: u64 = 16 << 20;
const SCALING_EXTENSION: &str = "WCS_service-extension_scaling";

pub struct WcsCoverage {
    pub url: String,
    pub coverage: String,
    pub nodata: Option<f64>,
    pub value_kind: ValueKind,
}

#[derive(Debug)]
struct CoverageDescription {
    crs: Crs,
    axis_labels: [String; 2],
    // the grid's labels for its columns and rows, which SCALESIZE takes
    grid_labels: Option<[String; 2]>,
    columns: usize,
    rows: usize,
    geotransform: [f64; 6],
    fields: usize,
    nil_value: Option<f64>,
}

struct Coverage {
    url: Url,
    coverage: String,
    description: CoverageDescription,
    scales: bool,
    bands: u16,
    dtype: Dtype,
    nodata: Option<f64>,
    value_kind: ValueKind,
    grid: GridSpec,
    units_per_cell: (f64, f64),
}

pub struct WcsSrc {
    service: Arc<Coverage>,
}

struct CellWindow {
    columns: Range<usize>,
    rows: Range<usize>,
}

fn source_error(message: impl Into<String>) -> Error {
    Error::Source(message.into())
}

fn request_url(url: &Url, parameters: &[(&str, &str)]) -> Url {
    let mut request = url.clone();
    let kept: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(name, _)| {
            let is_set = |(key, _): &(&str, &str)| name.eq_ignore_ascii_case(key);
            !parameters.iter().any(is_set)
        })
        .map(|(name, value)| (name.into_owned(), value.into_owned()))
        .collect();
    request
        .query_pairs_mut()
        .clear()
        .extend_pairs(kept)
        .extend_pairs(parameters);
    request
}

fn answer(url: &Url, most_bytes: u64) -> Result<Arc<Vec<u8>>> {
    RemoteRange::new(url.as_str())?
        .read_object(most_bytes)?
        .ok_or_else(|| source_error("not found"))
}

fn document(url: &Url, root: &str) -> Result<Element> {
    let named = |message: String| source_error(format!("{url}: {message}"));
    let body = answer(url, MOST_DOCUMENT_BYTES).map_err(|e| named(e.to_string()))?;
    let text = std::str::from_utf8(&body).map_err(|e| named(e.to_string()))?;
    let parsed = parse_xml(text).map_err(named)?;
    match parsed.children.into_iter().next() {
        Some(element) if element.name == root => Ok(element),
        Some(element) => Err(named(format!("answers a {}, not a {root}", element.name))),
        None => Err(named("answers an empty document".to_string())),
    }
}

fn descendant<'a>(node: &'a Element, path: &[&str]) -> Option<&'a Element> {
    path.iter().try_fold(node, |node, name| node.child(name))
}

fn required<'a>(node: &'a Element, path: &[&str]) -> Result<&'a Element> {
    descendant(node, path).ok_or_else(|| {
        source_error(format!(
            "the coverage description has no {}",
            path.join("/")
        ))
    })
}

fn pair(node: &Element, what: &str) -> Result<[f64; 2]> {
    let values = numbers(&node.text)?;
    match values.as_slice() {
        &[first, second] if first.is_finite() && second.is_finite() => Ok([first, second]),
        _ => Err(source_error(format!(
            "{what} is {:?}, not two numbers",
            node.text.trim()
        ))),
    }
}

fn labels(text: &str) -> Option<[String; 2]> {
    let labels: Vec<String> = text.split_whitespace().map(str::to_string).collect();
    labels.try_into().ok()
}

fn grid_size(grid: &Element) -> Result<[usize; 2]> {
    let envelope = required(grid, &["limits", "GridEnvelope"])?;
    let low = pair(required(envelope, &["low"])?, "the grid envelope's low")?;
    let high = pair(required(envelope, &["high"])?, "the grid envelope's high")?;
    let count = |axis: usize| {
        let cells = high[axis] - low[axis] + 1.0;
        match (1.0..=f64::from(i32::MAX)).contains(&cells) && cells.fract() == 0.0 {
            true => Ok(cells as usize),
            false => Err(source_error(format!("a grid axis has {cells} cells"))),
        }
    };
    Ok([count(0)?, count(1)?])
}

struct PlacedGrid {
    column_axis: usize,
    geotransform: [f64; 6],
}

fn envelope_bbox(envelope: &Element, swap: bool) -> Result<Bbox> {
    let corner = |name: &str| pair(required(envelope, &[name])?, name);
    let (low, high) = (corner("lowerCorner")?, corner("upperCorner")?);
    let (x, y) = if swap { (1, 0) } else { (0, 1) };
    Ok(Bbox::new(low[x], low[y], high[x], high[y]))
}

fn placed_by_vectors(
    grid: &Element,
    origin: &Element,
    size: [usize; 2],
    swap: bool,
    envelope: &Bbox,
) -> Result<PlacedGrid> {
    let in_xy = |[first, second]: [f64; 2]| match swap {
        true => [second, first],
        false => [first, second],
    };
    let [origin_x, origin_y] = in_xy(pair(origin, "the grid origin")?);
    let vectors = grid
        .children_named("offsetVector")
        .map(|vector| pair(vector, "an offsetVector").map(in_xy))
        .collect::<Result<Vec<_>>>()?;
    let (column_axis, width, row_step) = match *vectors.as_slice() {
        [[width, 0.0], [0.0, row_step]] => (0, width, row_step),
        [[0.0, row_step], [width, 0.0]] => (1, width, row_step),
        _ => {
            return Err(source_error(format!(
                "the grid's offset vectors are {vectors:?}, and only a grid along the crs axes is read"
            )));
        }
    };
    if !(width > 0.0 && row_step != 0.0) {
        return Err(source_error(format!(
            "the grid's cells are {width} by {row_step}"
        )));
    }
    let first_row_y = match row_step < 0.0 {
        true => origin_y,
        false => origin_y + row_step * (size[1 - column_axis] - 1) as f64,
    };
    let height = row_step.abs();
    // a gml grid's origin is the centre of its first cell, and MapServer writes the cell's corner
    let at_corner = (origin_x - envelope.min_x).abs() < width / 4.0;
    let (left, top) = match at_corner {
        true => (origin_x, first_row_y),
        false => (origin_x - width / 2.0, first_row_y + height / 2.0),
    };
    Ok(PlacedGrid {
        column_axis,
        geotransform: [left, width, 0.0, top, 0.0, -height],
    })
}

fn placed_by_envelope(envelope: &Bbox, size: [usize; 2]) -> Result<PlacedGrid> {
    let width = envelope.width() / size[0] as f64;
    let height = envelope.height() / size[1] as f64;
    if !(width > 0.0 && height > 0.0) {
        return Err(source_error("the coverage's envelope is empty"));
    }
    Ok(PlacedGrid {
        column_axis: 0,
        geotransform: [envelope.min_x, width, 0.0, envelope.max_y, 0.0, -height],
    })
}

fn nil_value(record: &Element) -> Result<Option<f64>> {
    let mut values = Vec::new();
    for field in record.children_named("field") {
        let text = descendant(field, &["Quantity", "nilValues", "NilValues", "nilValue"])
            .map(|node| node.text.trim())
            .filter(|text| !text.is_empty());
        let value = text
            .map(|text| {
                text.parse::<f64>()
                    .map_err(|_| source_error(format!("the nil value {text:?} is not a number")))
            })
            .transpose()?;
        values.push(value);
    }
    let Some(first) = values.first().copied() else {
        return Err(source_error("the coverage has no field"));
    };
    if values.iter().any(|value| *value != first) {
        return Err(source_error(format!(
            "the bands have the nil values {values:?}, set the layer's nodata to the one it takes"
        )));
    }
    Ok(first)
}

fn x_label_is_second(labels: &[String; 2], crs: &Crs, swap: bool) -> Result<bool> {
    let crs = crs.projicio()?;
    let axes = match &crs {
        iso19111::Crs::Geographic(geographic) => &geographic.coordinate_system.axes,
        iso19111::Crs::Projected(projected) => &projected.coordinate_system.axes,
        _ => return Ok(swap),
    };
    let x_axis = usize::from(swap);
    let matches = |label: &str, axis: usize| label.eq_ignore_ascii_case(&axes[axis].abbreviation);
    // GeoServer lists the labels of a northing first crs in the other order than its coordinates
    if matches(&labels[1], x_axis) && matches(&labels[0], 1 - x_axis) {
        return Ok(true);
    }
    if matches(&labels[0], x_axis) && matches(&labels[1], 1 - x_axis) {
        return Ok(false);
    }
    Ok(swap)
}

fn parsed_description(root: &Element, declared_nodata: Option<f64>) -> Result<CoverageDescription> {
    let coverage = required(root, &["CoverageDescription"])?;
    let envelope = descendant(coverage, &["boundedBy", "EnvelopeWithTimePeriod"])
        .map_or_else(|| required(coverage, &["boundedBy", "Envelope"]), Ok)?;
    let srs_name = envelope
        .attribute("srsName")
        .ok_or_else(|| source_error("the coverage's envelope has no srsName"))?;
    let crs = capabilities_crs(srs_name)?;
    let swap = !srs_name.ends_with("CRS84") && swaps_axes(srs_name, &crs)?;
    let label_text = envelope.attribute("axisLabels").unwrap_or("");
    let mut axis_labels = labels(label_text).ok_or_else(|| {
        source_error(format!(
            "the coverage's axes are {label_text:?}, and only a coverage of two axes is read"
        ))
    })?;
    if x_label_is_second(&axis_labels, &crs, swap)? {
        axis_labels.swap(0, 1);
    }
    let grid = required(coverage, &["domainSet", "RectifiedGrid"])?;
    let size = grid_size(grid)?;
    let corners = envelope_bbox(envelope, swap)?;
    let placed = match descendant(grid, &["origin", "Point", "pos"]) {
        Some(origin) => placed_by_vectors(grid, origin, size, swap, &corners)?,
        // fenestra describes a grid by its envelope and size alone
        None => placed_by_envelope(&corners, size)?,
    };
    let mut grid_labels = grid
        .child("axisLabels")
        .map(|node| node.text.as_str())
        .or_else(|| grid.attribute("axisLabels"))
        .and_then(labels);
    if let Some(grid_labels) = &mut grid_labels {
        // MapServer lists its columns first and labels them lat long
        let mislabelled = placed.column_axis == 0 && *grid_labels == ["lat", "long"];
        if placed.column_axis == 1 || mislabelled {
            grid_labels.swap(0, 1);
        }
    }
    let record = required(coverage, &["rangeType", "DataRecord"])?;
    Ok(CoverageDescription {
        crs,
        axis_labels,
        grid_labels,
        columns: size[placed.column_axis],
        rows: size[1 - placed.column_axis],
        geotransform: placed.geotransform,
        fields: record.children_named("field").count(),
        nil_value: match declared_nodata {
            Some(_) => None,
            None => nil_value(record)?,
        },
    })
}

fn has_scaling_profile(capabilities: &Element) -> bool {
    capabilities
        .child("ServiceIdentification")
        .into_iter()
        .flat_map(|service| service.children_named("Profile"))
        .any(|profile| profile.text.contains(SCALING_EXTENSION))
}

fn get_coverage_url(
    url: &Url,
    coverage: &str,
    description: &CoverageDescription,
    bbox: &Bbox,
    scaled_size: Option<(usize, usize)>,
) -> Url {
    let mut request = request_url(
        url,
        &[
            ("SERVICE", "WCS"),
            ("VERSION", "2.0.1"),
            ("REQUEST", "GetCoverage"),
            ("COVERAGEID", coverage),
            ("FORMAT", "image/tiff"),
        ],
    );
    let [x, y] = &description.axis_labels;
    let mut query = request.query_pairs_mut();
    query
        .append_pair("SUBSET", &format!("{x}({},{})", bbox.min_x, bbox.max_x))
        .append_pair("SUBSET", &format!("{y}({},{})", bbox.min_y, bbox.max_y));
    if let (Some((columns, rows)), Some([column_label, row_label])) =
        (scaled_size, &description.grid_labels)
    {
        let size = format!("{column_label}({columns}),{row_label}({rows})");
        query.append_pair("SCALESIZE", &size);
    }
    drop(query);
    request
}

struct CoverageRequest<'a> {
    url: &'a Url,
    bbox: Bbox,
    columns: usize,
    rows: usize,
    bands: usize,
}

struct CoverageTiff<'a> {
    reader: CogReader<&'a [u8]>,
    left: f64,
    top: f64,
    pixel_width: f64,
    pixel_height: f64,
}

impl CoverageRequest<'_> {
    fn answer(&self) -> Result<Arc<Vec<u8>>> {
        // a tiff pads its edge tiles, and the widest sample is 16 bytes
        let padded_cells = (self.columns + 1024) * (self.rows + 1024) * self.bands;
        answer(self.url, 16 * padded_cells as u64)
    }
}

fn coverage_tiff<'a>(request: &CoverageRequest, body: &'a [u8]) -> Result<CoverageTiff<'a>> {
    if !(body.starts_with(b"II") || body.starts_with(b"MM")) {
        let start = String::from_utf8_lossy(&body[..body.len().min(300)]);
        return Err(source_error(format!(
            "the answer is no tiff, it starts {start:?}"
        )));
    }
    let reader = CogReader::open(body)?;
    if let Georeferencing::Rotated(geotransform) = reader.georeferencing() {
        return Err(source_error(format!(
            "the answer has the rotated geotransform {geotransform:?}"
        )));
    }
    let meta = reader.meta()?;
    let (left, top) = (meta.origin_x, meta.origin_y);
    let (pixel_width, pixel_height) = (meta.pixel_width, meta.pixel_height);
    let level = &reader.levels()[0];
    if level.masked() {
        return Err(source_error(
            "the answer has a transparency mask, which is not read",
        ));
    }
    // fenestra answers one cell more on a side whose bound rounds past a cell edge
    const MOST_EXTRA_CELLS: usize = 2;
    let bbox = &request.bbox;
    let right = left + level.width as f64 * pixel_width;
    let bottom = top - level.height as f64 * pixel_height;
    let covers = left <= bbox.min_x + pixel_width / 2.0
        && right >= bbox.max_x - pixel_width / 2.0
        && top >= bbox.max_y - pixel_height / 2.0
        && bottom <= bbox.min_y + pixel_height / 2.0;
    let fits = level.width <= request.columns + MOST_EXTRA_CELLS
        && level.height <= request.rows + MOST_EXTRA_CELLS;
    if !covers || !fits {
        return Err(source_error(format!(
            "the answer is {} x {} cells over {left}, {bottom}, {right}, {top}, where {} x {} over {}, {}, {}, {} were requested",
            level.width,
            level.height,
            request.columns,
            request.rows,
            bbox.min_x,
            bbox.min_y,
            bbox.max_x,
            bbox.max_y
        )));
    }
    Ok(CoverageTiff {
        reader,
        left,
        top,
        pixel_width,
        pixel_height,
    })
}

impl CoverageDescription {
    fn bbox(&self, window: &CellWindow) -> Bbox {
        let [left, width, _, top, _, row_step] = self.geotransform;
        Bbox::new(
            left + window.columns.start as f64 * width,
            top + window.rows.end as f64 * row_step,
            left + window.columns.end as f64 * width,
            top + window.rows.start as f64 * row_step,
        )
    }
}

impl WcsSrc {
    pub fn open(coverage: &WcsCoverage) -> Result<WcsSrc> {
        WcsSrc::open_cells(coverage)?.square_cells()
    }

    pub fn open_cells(coverage: &WcsCoverage) -> Result<StoredRaster<WcsSrc>> {
        let url = Url::parse(&coverage.url)
            .map_err(|e| source_error(format!("{}: {e}", coverage.url)))?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(source_error(format!("{url}: a wcs url is http or https")));
        }
        let service_request = |request: &str| {
            request_url(
                &url,
                &[
                    ("SERVICE", "WCS"),
                    ("VERSION", "2.0.1"),
                    ("REQUEST", request),
                ],
            )
        };
        let mut capabilities_url = service_request("GetCapabilities");
        capabilities_url
            .query_pairs_mut()
            .append_pair("ACCEPTVERSIONS", "2.0.1");
        let capabilities = document(&capabilities_url, "Capabilities")?;
        let version = capabilities.attribute("version").unwrap_or("none");
        if !version.starts_with("2.0") {
            return Err(source_error(format!(
                "{url}: the server answers with WCS version {version}, and 2.0.1 is read"
            )));
        }
        let describe_url = request_url(
            &service_request("DescribeCoverage"),
            &[("COVERAGEID", &coverage.coverage)],
        );
        let description = document(&describe_url, "CoverageDescriptions")
            .and_then(|root| parsed_description(&root, coverage.nodata))
            .map_err(|e| source_error(format!("coverage {}: {e}", coverage.coverage)))?;
        let scales = has_scaling_profile(&capabilities);
        if scales && description.grid_labels.is_none() {
            return Err(source_error(format!(
                "{describe_url}: the grid has no two axisLabels to scale by"
            )));
        }

        // a description gives no sample type, so the first cells do, as in gdal's WCS driver
        let first_cells = CellWindow {
            columns: 0..description.columns.min(2),
            rows: 0..description.rows.min(2),
        };
        let bbox = description.bbox(&first_cells);
        let probe_url = get_coverage_url(&url, &coverage.coverage, &description, &bbox, None);
        let named = |e: Error| source_error(format!("{probe_url}: {e}"));
        let probe_request = CoverageRequest {
            url: &probe_url,
            bbox,
            columns: first_cells.columns.len(),
            rows: first_cells.rows.len(),
            bands: description.fields,
        };
        let probe_body = probe_request.answer().map_err(named)?;
        let probe = coverage_tiff(&probe_request, &probe_body).map_err(named)?;
        let level = &probe.reader.levels()[0];
        let format = level.sample_format();
        // GeoServer lists 256 as the nil value of byte bands, which no cell can hold
        let nil_value = description
            .nil_value
            .filter(|&nil| Dtype::from_format(format, Some(nil)).is_ok());
        let nodata = match level.nodata() {
            Some(_) => coverage.nodata,
            None => coverage.nodata.or(nil_value),
        };
        let dtype = cog_dtype(&probe.reader, nodata).map_err(named)?;
        let bands = u16::try_from(level.samples)
            .map_err(|_| named(source_error(format!("{} bands", level.samples))))?;

        let geotransform = description.geotransform;
        let grid = served_grid(geotransform);
        let units_per_cell = match square_pixel_grid(geotransform) {
            Ok(_) => (1.0, 1.0),
            Err(_) => (geotransform[1], -geotransform[5]),
        };
        let cells = WcsSrc {
            service: Arc::new(Coverage {
                url,
                coverage: coverage.coverage.clone(),
                description,
                scales,
                bands,
                dtype,
                nodata,
                value_kind: coverage.value_kind,
                grid: GridSpec {
                    origin_x: grid.origin_x,
                    origin_y: grid.origin_y,
                    base_resolution: grid.pixel_size,
                    chunk_px: CHUNK_PX,
                    chunk_px_halving_levels: 0,
                },
                units_per_cell,
            }),
        };
        Ok(StoredRaster {
            cells,
            geotransform,
        })
    }
}

impl Coverage {
    fn cell_window(&self, bbox: &Bbox) -> CellWindow {
        let grid = &self.grid;
        let cells = |length: f64, count: usize| {
            (length / grid.base_resolution)
                .round()
                .clamp(0.0, count as f64) as usize
        };
        let (columns, rows) = (self.description.columns, self.description.rows);
        CellWindow {
            columns: cells(bbox.min_x - grid.origin_x, columns)
                ..cells(bbox.max_x - grid.origin_x, columns),
            rows: cells(grid.origin_y - bbox.max_y, rows)..cells(grid.origin_y - bbox.min_y, rows),
        }
    }

    fn read_bands(&self, req: &WindowReq) -> Result<RasterBands> {
        let window = self.cell_window(&req.bbox);
        if window.columns.is_empty() || window.rows.is_empty() {
            let columns = (req.bbox.width() / req.resolution).round() as usize;
            let rows = (req.bbox.height() / req.resolution).round() as usize;
            let absent = absent_band(self.dtype, columns, rows, req.resolution);
            return RasterBands::new(vec![absent; usize::from(self.bands)]);
        }
        let decimation = req.resolution / self.grid.base_resolution;
        let scaled = |cells: usize| ((cells as f64 / decimation).round() as usize).max(1);
        let scaled_size = (self.scales && decimation > 1.0)
            .then(|| (scaled(window.columns.len()), scaled(window.rows.len())));
        let (columns, rows) = scaled_size.unwrap_or((window.columns.len(), window.rows.len()));
        let bands = usize::from(self.bands);
        if columns * rows * bands > MOST_CELLS_PER_READ {
            return Err(source_error(format!(
                "coverage {}: this zoomed out read takes {columns} x {rows} cells of {bands} bands, more than the {MOST_CELLS_PER_READ} geoplumb requests at once, and the server lists no {SCALING_EXTENSION}",
                self.coverage
            )));
        }
        let bbox = self.description.bbox(&window);
        let url = get_coverage_url(
            &self.url,
            &self.coverage,
            &self.description,
            &bbox,
            scaled_size,
        );
        let named = |e: Error| source_error(format!("{url}: {e}"));
        let request = CoverageRequest {
            url: &url,
            bbox,
            columns,
            rows,
            bands,
        };
        let body = request.answer().map_err(named)?;
        let answer = coverage_tiff(&request, &body).map_err(named)?;
        let level = &answer.reader.levels()[0];
        let dtype = cog_dtype(&answer.reader, self.nodata).map_err(named)?;
        if (dtype, level.samples) != (self.dtype, bands) {
            return Err(named(source_error(format!(
                "the answer has {} bands of {dtype:?}, and the first one had {bands} of {:?}, a nodata set on the layer replaces both",
                level.samples, self.dtype
            ))));
        }
        let [left, _, _, top, _, _] = self.description.geotransform;
        let (unit_width, unit_height) = self.units_per_cell;
        let origin = (
            self.grid.origin_x + (answer.left - left) / unit_width,
            self.grid.origin_y - (top - answer.top) / unit_height,
        );
        let pixel = (
            answer.pixel_width / unit_width,
            answer.pixel_height / unit_height,
        );
        let sampling = LevelSampling::new(req, origin, pixel, (level.width, level.height));
        let stored = read_window(
            &answer.reader,
            0,
            (sampling.columns.read_start, sampling.rows.read_start),
            (sampling.columns.read_len, sampling.rows.read_len),
            self.nodata.map(Nodata::F64),
        )
        .map_err(named)?;
        let bands = stored
            .iter()
            .map(|band| sampling.output_band(band, self.value_kind))
            .collect::<Result<_>>()?;
        RasterBands::new(bands)
    }
}

impl Source for WcsSrc {
    fn identity(&self) -> String {
        let service = &self.service;
        format!(
            "WcsSrc url={} coverage={:?} description={:?} scales={} bands={} dtype={:?} value_kind={:?}",
            service.url,
            service.coverage,
            service.description,
            service.scales,
            service.bands,
            service.dtype,
            service.value_kind
        )
    }

    fn identity_names_data_version(&self) -> bool {
        false
    }

    fn constraint(&self) -> Constraint {
        let service = &self.service;
        let pattern = |chunk_px| {
            CapsPattern::Raster(RasterPattern {
                dtypes: SetField::one(BandDtypes::from(service.dtype)),
                bands: SetField::one(service.bands),
                crs: SetField::one(service.description.crs.clone()),
                resolution: ResRange::at_least(service.grid.base_resolution),
                chunk_px,
                value_kinds: SetField::one(BandKinds::from(service.value_kind)),
                masked: SetField::one(false),
            })
        };
        // smaller chunks send the server more requests
        Constraint::Produces(CapsSet {
            alternatives: vec![pattern(SetField::one(CHUNK_PX)), pattern(SetField::Any)],
        })
    }

    fn grid(&self) -> GridSpec {
        self.service.grid
    }

    fn extent(&self) -> Option<Bbox> {
        let service = &self.service;
        let grid = &service.grid;
        let length = |cells: usize| cells as f64 * grid.base_resolution;
        Some(Bbox::new(
            grid.origin_x,
            grid.origin_y - length(service.description.rows),
            grid.origin_x + length(service.description.columns),
            grid.origin_y,
        ))
    }

    fn read<'a>(&'a self, req: &'a WindowReq) -> BoxFuture<'a, Result<Chunk>> {
        let service = self.service.clone();
        let req = *req;
        Box::pin(async move {
            crate::engine::offload(move || {
                Ok(Chunk::Raster(RasterChunk {
                    bands: service.read_bands(&req)?,
                    bbox: req.bbox,
                    resolution: req.resolution,
                    crs: service.description.crs.clone(),
                }))
            })
            .await
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Described {
        xml: &'static str,
        crs: &'static str,
        size: (usize, usize),
        geotransform: [f64; 6],
        nil_value: Option<f64>,
        // the subsets gdal 3.13's WCS driver requests for the first two columns and rows, given its options for the server
        subsets: [&'static str; 2],
        scale_size: &'static str,
    }

    macro_rules! description {
        ($server:literal) => {
            include_str!(concat!(
                "../../tests/wcs_fixture/DescribeCoverage-",
                $server,
                "-2.0.1.xml"
            ))
        };
    }

    fn parsed(xml: &str) -> Result<CoverageDescription> {
        let document = parse_xml(xml).unwrap();
        parsed_description(&document.children[0], None)
    }

    #[test]
    fn descriptions_of_five_servers_give_the_grid_and_subsets_gdal_uses() {
        let cases = [
            Described {
                xml: description!("GeoServer"),
                crs: "EPSG:2393",
                size: (18520, 38170),
                geotransform: [
                    3061592.6391462097,
                    20.00803035910304,
                    0.0,
                    7307056.899896299,
                    0.0,
                    -20.00803035910304,
                ],
                nil_value: Some(255.0),
                subsets: [
                    "Y(3061592.6391462097,3061632.655206928)",
                    "X(7307016.8838355802,7307056.8998962985)",
                ],
                scale_size: "i(60),j(38)",
            },
            Described {
                xml: description!("GeoServer2"),
                crs: "EPSG:3047",
                size: (33879, 30333),
                geotransform: [61619.99999999983, 20.0, 0.0, 7217020.0, 0.0, -20.0],
                nil_value: Some(256.0),
                subsets: [
                    "E(61619.99999999983,61659.99999999983)",
                    "N(7216980,7217020)",
                ],
                scale_size: "i(60),j(38)",
            },
            Described {
                xml: description!("MapServer"),
                crs: "EPSG:4326",
                size: (2977, 3883),
                geotransform: [9.83125, 0.004167, 0.0, 46.189583, 0.0, -0.004167],
                nil_value: None,
                subsets: ["long(9.83125,9.839584)", "lat(46.181249,46.189583)"],
                scale_size: "long(60),lat(38)",
            },
            Described {
                xml: description!("Rasdaman"),
                crs: "EPSG:4326",
                size: (18000, 9000),
                geotransform: [-180.0, 0.02, 0.0, 90.0, 0.0, -0.02],
                nil_value: None,
                subsets: ["Long(-180,-179.96)", "Lat(89.96,90)"],
                scale_size: "Long(60),Lat(38)",
            },
            Described {
                xml: description!("ArcGIS"),
                crs: "EPSG:3067",
                size: (24100, 34819),
                geotransform: [
                    61676.038377249904,
                    19.999999999999996,
                    0.0,
                    7302211.143208431,
                    0.0,
                    -20.0,
                ],
                nil_value: None,
                subsets: [
                    "x(61676.038377249904,61716.038377249904)",
                    "y(7302171.143208431,7302211.143208431)",
                ],
                scale_size: "x(60),y(38)",
            },
        ];
        let subset_numbers = |subset: &str| -> (String, [f64; 2]) {
            let (label, numbers) = subset.trim_end_matches(')').split_once('(').unwrap();
            let (low, high) = numbers.split_once(',').unwrap();
            (label.into(), [low.parse().unwrap(), high.parse().unwrap()])
        };
        for case in cases {
            let description = parsed(case.xml).unwrap();
            let name = case.crs;
            assert_eq!(description.crs, Crs::parse(case.crs).unwrap());
            assert_eq!((description.columns, description.rows), case.size, "{name}");
            for (found, expected) in description.geotransform.iter().zip(case.geotransform) {
                assert!(
                    (found - expected).abs() <= 1e-15 * expected.abs().max(1e6),
                    "{name}: {:?}",
                    description.geotransform
                );
            }
            assert_eq!(description.nil_value, case.nil_value, "{name}");
            let window = CellWindow {
                columns: 0..2,
                rows: 0..2,
            };
            let url = get_coverage_url(
                &Url::parse("http://127.0.0.1/wcs?map=a.map&version=1.0.0").unwrap(),
                "a b",
                &description,
                &description.bbox(&window),
                Some((60, 38)),
            );
            let values = |name: &str| -> Vec<String> {
                url.query_pairs()
                    .filter(|(key, _)| key.eq_ignore_ascii_case(name))
                    .map(|(_, value)| value.into_owned())
                    .collect()
            };
            for (sent, expected) in values("SUBSET").iter().zip(case.subsets) {
                let (label, numbers) = subset_numbers(sent);
                let (expected_label, expected_numbers) = subset_numbers(expected);
                assert_eq!(label, expected_label, "{name}");
                for (number, expected) in numbers.iter().zip(expected_numbers) {
                    assert!((number - expected).abs() < 1e-7, "{name}: {sent}");
                }
            }
            assert_eq!(values("SCALESIZE"), [case.scale_size], "{name}");
            assert_eq!(values("VERSION"), ["2.0.1"]);
            assert_eq!(values("MAP"), ["a.map"]);
            assert_eq!(values("COVERAGEID"), ["a b"]);
        }
    }

    #[test]
    fn a_coverage_with_a_time_axis_is_refused() {
        let error = parsed(description!("Rasdaman2")).unwrap_err().to_string();
        assert!(
            error.contains("two axes") || error.contains("crs"),
            "{error}"
        );
    }
}
