use std::collections::{BTreeMap, HashMap};

use projicio_core::Coord3d;

use crate::caps::Crs;
use crate::elements::RemoteRange;
use crate::elements::tile_service::{
    TileMatrix, TileOrigin, TileServiceSrc, gdal_true, url_with_parameter,
};
use crate::elements::xml::{Element, parse_xml};
use crate::error::{Error, Result};
use crate::window::Bbox;

pub struct WmtsLayer {
    pub capabilities_url: String,
    pub layer: String,
    pub tile_matrix_set: Option<String>,
    pub style: Option<String>,
    pub bands: u16,
}

// OGC WMTS scale denominators count 0.28 mm pixels, and gdal converts metres to degrees on the WGS 84 equator
const METRES_PER_SCALE_PIXEL: f64 = 0.00028;
const DEGREES_PER_METRE: f64 = 180.0 / std::f64::consts::PI / 6378137.0;

fn child_text<'a>(node: &'a Element, name: &str) -> Option<&'a str> {
    node.child(name)
        .map(|child| child.text.trim())
        .filter(|text| !text.is_empty())
}

pub(crate) fn capabilities_crs(text: &str) -> Result<Crs> {
    if text.ends_with("CRS84") {
        return Ok(Crs::wgs84());
    }
    // urn:ogc:def:crs:EPSG::3857 and http://www.opengis.net/def/crs/EPSG/0/3857 end in the code
    if text.contains("EPSG") {
        let code = text.rsplit([':', '/']).next().unwrap_or(text);
        return Crs::parse(&format!("EPSG:{code}"));
    }
    Crs::parse(text)
}

pub(crate) fn swaps_axes(text: &str, crs: &Crs) -> Result<bool> {
    // gdal reads coordinates under an EPSG:code crs name in x, y order, whatever the code's axis order
    let epsg_prefixed = text
        .get(..5)
        .is_some_and(|start| start.eq_ignore_ascii_case("EPSG:"));
    Ok(!epsg_prefixed && crs.lists_northing_first()?)
}

pub(crate) fn numbers(text: &str) -> Result<Vec<f64>> {
    text.split_whitespace()
        .map(|number| {
            number
                .parse()
                .map_err(|_| Error::Source(format!("{number:?} is not a number")))
        })
        .collect()
}

fn corners_bbox(node: &Element, swap: bool) -> Result<Bbox> {
    let corner = |name| -> Result<(f64, f64)> {
        let text = child_text(node, name)
            .ok_or_else(|| Error::Source(format!("a bounding box has no {name}")))?;
        match numbers(text)?.as_slice() {
            [first, second] if swap => Ok((*second, *first)),
            [first, second] => Ok((*first, *second)),
            _ => Err(Error::Source(format!("{name} {text:?} is not two numbers"))),
        }
    };
    let (min_x, min_y) = corner("LowerCorner")?;
    let (max_x, max_y) = corner("UpperCorner")?;
    Ok(Bbox::new(min_x, min_y, max_x, max_y))
}

fn matrix_extent(matrix: &TileMatrix) -> Bbox {
    let tile_width = matrix.pixel_size * matrix.tile_width as f64;
    let tile_height = matrix.pixel_size * matrix.tile_height as f64;
    Bbox::new(
        matrix.left + matrix.tile_columns.start as f64 * tile_width,
        matrix.top - matrix.tile_rows.end as f64 * tile_height,
        matrix.left + matrix.tile_columns.end as f64 * tile_width,
        matrix.top - matrix.tile_rows.start as f64 * tile_height,
    )
}

fn transformed_points(
    from: &Crs,
    to: &Crs,
    points: &[(f64, f64)],
) -> Result<Vec<Option<(f64, f64)>>> {
    let transform = projicio_core::Transform::new(&from.transform_input(), &to.transform_input())
        .map_err(|e| Error::Projection(e.to_string()))?;
    Ok(points
        .iter()
        .map(|&(x, y)| {
            let point = transform.convert(Coord3d::new(x, y, 0.0)).ok()?;
            (point.x.is_finite() && point.y.is_finite()).then_some((point.x, point.y))
        })
        .collect())
}

fn envelope(points: &[(f64, f64)]) -> Bbox {
    points.iter().fold(
        Bbox::new(
            f64::INFINITY,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NEG_INFINITY,
        ),
        |bbox, &(x, y)| {
            Bbox::new(
                bbox.min_x.min(x),
                bbox.min_y.min(y),
                bbox.max_x.max(x),
                bbox.max_y.max(y),
            )
        },
    )
}

fn layer_bbox_in_matrix_crs(
    bbox_crs: &Crs,
    bbox: &Bbox,
    matrix_crs: &Crs,
    finest: &TileMatrix,
) -> Result<Option<Bbox>> {
    // gdal's WMTS driver drops a layer bbox equal to the finest tile matrix's extent densified 20 steps per edge
    let extent = matrix_extent(finest);
    let steps = 20;
    let along = |from: f64, to: f64, step: usize| from + (to - from) * step as f64 / steps as f64;
    let edges: Vec<(f64, f64)> = (0..=steps)
        .flat_map(|step| {
            let x = along(extent.min_x, extent.max_x, step);
            let y = along(extent.min_y, extent.max_y, step);
            [
                (x, extent.min_y),
                (x, extent.max_y),
                (extent.min_x, y),
                (extent.max_x, y),
            ]
        })
        .collect();
    // points that fail to transform are left out of gdal's envelope
    let transformed: Vec<(f64, f64)> = transformed_points(matrix_crs, bbox_crs, &edges)?
        .into_iter()
        .flatten()
        .collect();
    let densified = envelope(&transformed);
    let close = |a: f64, b: f64| (a - b).abs() < 1e-5 * a.abs().max(b.abs());
    let same = close(bbox.min_x, densified.min_x)
        && close(bbox.min_y, densified.min_y)
        && close(bbox.max_x, densified.max_x)
        && close(bbox.max_y, densified.max_y);
    if same {
        return Ok(None);
    }
    let corners = [
        (bbox.min_x, bbox.min_y),
        (bbox.max_x, bbox.min_y),
        (bbox.max_x, bbox.max_y),
        (bbox.min_x, bbox.max_y),
    ];
    // gdal's area comes from the tile matrix set when a layer bbox corner fails to transform, as the poles do into web mercator
    let corners: Option<Vec<(f64, f64)>> = transformed_points(bbox_crs, matrix_crs, &corners)?
        .into_iter()
        .collect();
    Ok(corners.map(|corners| envelope(&corners)))
}

struct TileLimits {
    columns: std::ops::Range<i64>,
    rows: std::ops::Range<i64>,
}

fn tile_limits(link: &Element) -> Result<HashMap<String, TileLimits>> {
    let Some(set_limits) = link.child("TileMatrixSetLimits") else {
        return Ok(HashMap::new());
    };
    set_limits
        .children_named("TileMatrixLimits")
        .map(|limits| {
            let value = |name: &'static str| -> Result<i64> {
                let text = child_text(limits, name)
                    .ok_or_else(|| Error::Source(format!("a TileMatrixLimits has no {name}")))?;
                text.parse()
                    .map_err(|_| Error::Source(format!("{name} {text:?} is not a whole number")))
            };
            let matrix = child_text(limits, "TileMatrix")
                .ok_or_else(|| Error::Source("a TileMatrixLimits names no TileMatrix".into()))?;
            let tile_limits = TileLimits {
                columns: value("MinTileCol")?..value("MaxTileCol")? + 1,
                rows: value("MinTileRow")?..value("MaxTileRow")? + 1,
            };
            Ok((matrix.to_string(), tile_limits))
        })
        .collect()
}

struct MatrixSet {
    crs_text: String,
    crs: Crs,
    bbox: Option<Bbox>,
    matrices: Vec<TileMatrix>,
    unlimited_union: Bbox,
}

fn matrix_set(node: &Element, limits: &HashMap<String, TileLimits>) -> Result<MatrixSet> {
    let crs_text = child_text(node, "SupportedCRS")
        .ok_or_else(|| Error::Source("the tile matrix set has no SupportedCRS".into()))?;
    let crs = capabilities_crs(crs_text)?;
    let swap = swaps_axes(crs_text, &crs)?;
    let geographic = crs.is_geographic()?;
    let identifier = child_text(node, "Identifier").unwrap_or("");
    let well_known = child_text(node, "WellKnownScaleSet").unwrap_or("");
    let bbox = match node.child("BoundingBox") {
        Some(bbox) => match bbox.attribute("crs") {
            None | Some("") => Some(corners_bbox(bbox, swap)?),
            Some(bbox_crs) if bbox_crs == crs_text => Some(corners_bbox(bbox, swap)?),
            Some(_) => None,
        },
        None => {
            let whole_world = ["GoogleCRS84Quad", "GlobalCRS84Scale"].iter().any(|name| {
                identifier.eq_ignore_ascii_case(name)
                    || well_known.eq_ignore_ascii_case(&format!("urn:ogc:def:wkss:OGC:1.0:{name}"))
            });
            whole_world.then(|| Bbox::new(-180.0, -90.0, 180.0, 90.0))
        }
    };
    let mut matrices = Vec::new();
    let mut unlimited_extents = Vec::new();
    for matrix in node.children_named("TileMatrix") {
        let text = |name: &'static str| {
            child_text(matrix, name)
                .ok_or_else(|| Error::Source(format!("a TileMatrix has no {name}")))
        };
        let whole = |name: &'static str| -> Result<i64> {
            let value = text(name)?;
            value
                .parse()
                .map_err(|_| Error::Source(format!("{name} {value:?} is not a whole number")))
        };
        let identifier = text("Identifier")?.to_string();
        let scale = numbers(text("ScaleDenominator")?)?;
        let corner = numbers(text("TopLeftCorner")?)?;
        let (&[scale], &[first, second]) = (scale.as_slice(), corner.as_slice()) else {
            return Err(Error::Source(format!(
                "tile matrix {identifier} has no single ScaleDenominator or two TopLeftCorner numbers"
            )));
        };
        let (left, top) = if swap {
            (second, first)
        } else {
            (first, second)
        };
        let (matrix_width, matrix_height) = (whole("MatrixWidth")?, whole("MatrixHeight")?);
        // gdal skips tile matrices with no tiles
        if matrix_width < 1 || matrix_height < 1 {
            continue;
        }
        let mut tile_columns = 0..matrix_width;
        let mut tile_rows = 0..matrix_height;
        if let Some(limits) = limits.get(&identifier) {
            tile_columns = tile_columns.start.max(limits.columns.start)
                ..tile_columns.end.min(limits.columns.end);
            tile_rows = tile_rows.start.max(limits.rows.start)..tile_rows.end.min(limits.rows.end);
        }
        let metres = scale * METRES_PER_SCALE_PIXEL;
        let pixel_size = if geographic {
            metres * DEGREES_PER_METRE
        } else {
            metres
        };
        let (tile_width, tile_height) = (whole("TileWidth")?, whole("TileHeight")?);
        unlimited_extents.push(Bbox::new(
            left,
            top - (matrix_height * tile_height) as f64 * pixel_size,
            left + (matrix_width * tile_width) as f64 * pixel_size,
            top,
        ));
        matrices.push(TileMatrix {
            identifier,
            pixel_size,
            left,
            top,
            tile_width,
            tile_height,
            tile_columns,
            tile_rows,
        });
    }
    let unlimited_union = unlimited_extents
        .into_iter()
        .reduce(|a, b| a.union(&b))
        .ok_or_else(|| Error::Source("the tile matrix set has no tile matrix".into()))?;
    Ok(MatrixSet {
        crs_text: crs_text.to_string(),
        crs,
        bbox,
        matrices,
        unlimited_union,
    })
}

fn layer_bboxes<'a>(layer: &'a Element, contents: &'a Element) -> BTreeMap<String, &'a Element> {
    let mut bboxes = BTreeMap::new();
    let single_set_crs = {
        let mut sets = contents.children_named("TileMatrixSet");
        match (sets.next(), sets.next()) {
            (Some(set), None) => child_text(set, "SupportedCRS"),
            _ => None,
        }
    };
    for bbox in &layer.children {
        let crs = match (bbox.name.as_str(), bbox.attribute("crs")) {
            ("WGS84BoundingBox" | "BoundingBox", Some(crs)) if !crs.is_empty() => crs,
            ("WGS84BoundingBox", _) => "EPSG:4326",
            ("BoundingBox", _) => match single_set_crs {
                Some(crs) => crs,
                None => continue,
            },
            _ => continue,
        };
        bboxes.insert(crs.to_string(), bbox);
    }
    bboxes
}

fn layer_area(layer: &Element, contents: &Element, set: &MatrixSet) -> Result<Option<Bbox>> {
    let bboxes = layer_bboxes(layer, contents);
    let finest = set
        .matrices
        .last()
        .expect("matrix_set refuses a set with no matrix");
    if let Some(&bbox) = bboxes.get(&set.crs_text) {
        return Ok(Some(corners_bbox(
            bbox,
            swaps_axes(&set.crs_text, &set.crs)?,
        )?));
    }
    // gdal's WMTS driver uses the layer bbox in the first crs that parses, in crs name order
    for (crs_text, &bbox) in &bboxes {
        let Ok(bbox_crs) = capabilities_crs(crs_text) else {
            continue;
        };
        let bbox = corners_bbox(bbox, swaps_axes(crs_text, &bbox_crs)?)?;
        return layer_bbox_in_matrix_crs(&bbox_crs, &bbox, &set.crs, finest);
    }
    Ok(None)
}

struct Selected<'a> {
    layer: &'a Element,
    link: &'a Element,
    set: &'a Element,
    style: String,
}

fn selected<'a>(contents: &'a Element, wmts: &WmtsLayer) -> Result<Selected<'a>> {
    let layer = contents
        .children_named("Layer")
        .find(|layer| child_text(layer, "Identifier") == Some(wmts.layer.as_str()))
        .ok_or_else(|| Error::Source(format!("the capabilities list no layer {}", wmts.layer)))?;
    if layer.child("Dimension").is_some() {
        return Err(Error::Source(format!(
            "layer {} has dimensions, which geoplumb does not fill in",
            wmts.layer
        )));
    }
    let sets: Vec<&Element> = contents.children_named("TileMatrixSet").collect();
    let set_named = |name: &str| {
        sets.iter().copied().find(|set| {
            child_text(set, "Identifier").is_some_and(|id| id.eq_ignore_ascii_case(name))
        })
    };
    let (link, set) = layer
        .children_named("TileMatrixSetLink")
        .filter_map(|link| {
            let name = child_text(link, "TileMatrixSet")?;
            let wanted = wmts
                .tile_matrix_set
                .as_deref()
                .is_none_or(|wanted| wanted == name);
            wanted
                .then(|| set_named(name).map(|set| (link, set)))
                .flatten()
        })
        .next()
        .ok_or_else(|| {
            Error::Source(format!(
                "layer {} links no tile matrix set {}",
                wmts.layer,
                wmts.tile_matrix_set
                    .as_deref()
                    .unwrap_or("the capabilities define")
            ))
        })?;
    let styles: Vec<&Element> = layer.children_named("Style").collect();
    let style_name = |style: &&Element| child_text(style, "Identifier").unwrap_or("").to_string();
    // gdal's default style is the last marked isDefault, else the first
    let default_style = styles
        .iter()
        .rfind(|style| style.attribute("isDefault").is_some_and(gdal_true))
        .or(styles.first());
    let style = match &wmts.style {
        Some(wanted) if styles.iter().any(|style| style_name(style) == *wanted) => wanted.clone(),
        Some(wanted) => {
            return Err(Error::Source(format!(
                "layer {} has no style {wanted}",
                wmts.layer
            )));
        }
        None => default_style
            .map(style_name)
            .ok_or_else(|| Error::Source(format!("layer {} has no style", wmts.layer)))?,
    };
    Ok(Selected {
        layer,
        link,
        set,
        style,
    })
}

fn kvp_get_tile_url(capabilities: &Element) -> Option<&str> {
    let operations = capabilities.child("OperationsMetadata")?;
    let get_tile = operations.children_named("Operation").find(|operation| {
        operation
            .attribute("name")
            .is_some_and(|name| name.eq_ignore_ascii_case("GetTile"))
    })?;
    let http = get_tile.child("DCP").and_then(|dcp| dcp.child("HTTP"))?;
    // gdal's KVP url is the href of the last Get whose constraint allows KVP or that has no constraint
    http.children_named("Get")
        .filter(|get| {
            let encoding = get
                .child("Constraint")
                .and_then(|constraint| constraint.child("AllowedValues"))
                .and_then(|allowed| child_text(allowed, "Value"))
                .unwrap_or("KVP");
            encoding.eq_ignore_ascii_case("KVP")
        })
        .filter_map(|get| get.attribute("href"))
        .last()
}

fn tile_url_template(
    capabilities: &Element,
    selected: &Selected,
    set_name: &str,
    layer: &str,
) -> Result<String> {
    let rest = selected
        .layer
        .children_named("ResourceURL")
        .find(|url| {
            url.attribute("resourceType")
                .is_some_and(|kind| kind.eq_ignore_ascii_case("tile"))
        })
        .and_then(|url| url.attribute("template"));
    if let Some(template) = rest {
        return Ok(template
            .replace("{Style}", &selected.style)
            .replace("{TileMatrixSet}", set_name));
    }
    let href = kvp_get_tile_url(capabilities).ok_or_else(|| {
        Error::Source("the capabilities give no RESTful nor KVP GetTile url".into())
    })?;
    let formats: Vec<&str> = selected
        .layer
        .children_named("Format")
        .map(|format| format.text.trim())
        .filter(|format| !format.is_empty())
        .collect();
    // gdal's GetTile requests use image/png when the layer lists it, else the first format
    let format = formats
        .iter()
        .find(|format| format.eq_ignore_ascii_case("image/png"))
        .or(formats.first())
        .copied()
        .ok_or_else(|| Error::Source(format!("layer {layer} lists no Format")))?;
    let parameters = [
        ("service", "WMTS"),
        ("request", "GetTile"),
        ("version", "1.0.0"),
        ("layer", layer),
        ("style", selected.style.as_str()),
        ("format", format),
        ("TileMatrixSet", set_name),
    ];
    let url = parameters
        .iter()
        .fold(href.to_string(), |url, (key, value)| {
            url_with_parameter(&url, key, Some(value))
        });
    Ok(url + "&TileMatrix={TileMatrix}&TileRow={TileRow}&TileCol={TileCol}")
}

fn pyramid(matrices: &[TileMatrix], area: &Bbox) -> Option<(Bbox, Vec<TileMatrix>)> {
    let max = f64::from(i32::MAX);
    // gdal's WMTS driver skips the finer matrices whose pixel counts overflow a 32 bit int
    let base_index = matrices.iter().rposition(|matrix| {
        area.width() / matrix.pixel_size <= max && area.height() / matrix.pixel_size <= max
    })?;
    let base = &matrices[base_index];
    // gdal's WMTS driver aligns the area on the base matrix's pixels and rounds its size
    let pixel = base.pixel_size;
    let left = base.left + ((area.min_x - base.left) / pixel + 1e-10).floor() * pixel;
    let top = base.top + ((area.max_y - base.top) / pixel - 1e-10).ceil() * pixel;
    let columns = (0.5 + (area.max_x - left) / pixel).trunc();
    let rows = (0.5 + (top - area.min_y) / pixel).trunc();
    let extent = Bbox::new(left, top - rows * pixel, left + columns * pixel, top);
    let finest_first = matrices[..=base_index]
        .iter()
        .rev()
        .enumerate()
        // gdal's WMTS driver stops at the first overview under 128 pixels on a side
        .take_while(|(index, matrix)| {
            let scale = pixel / matrix.pixel_size;
            *index == 0
                || (0.5 + columns * scale).trunc() >= 128.0 && (0.5 + rows * scale).trunc() >= 128.0
        })
        .map(|(_, matrix)| matrix.clone())
        .collect();
    Some((extent, finest_first))
}

impl TileServiceSrc {
    pub fn wmts(wmts: &WmtsLayer) -> Result<Self> {
        let named = |detail: String| Error::Source(format!("{}: {detail}", wmts.capabilities_url));
        let bytes = RemoteRange::new(&wmts.capabilities_url)?
            .read_object(u64::MAX)?
            .ok_or_else(|| named("not found".into()))?;
        let text = std::str::from_utf8(&bytes).map_err(|e| named(e.to_string()))?;
        let document = parse_xml(text).map_err(named)?;
        let capabilities = document
            .children
            .first()
            .ok_or_else(|| named("the capabilities hold no element".into()))?;
        let contents = capabilities
            .child("Contents")
            .ok_or_else(|| named("the capabilities have no Contents".into()))?;
        let selected = selected(contents, wmts).map_err(|e| named(e.to_string()))?;
        let set_name = child_text(selected.set, "Identifier")
            .unwrap_or("")
            .to_string();
        let limits = tile_limits(selected.link)?;
        let set = matrix_set(selected.set, &limits).map_err(|e| named(e.to_string()))?;
        let finest = set
            .matrices
            .last()
            .expect("matrix_set refuses a set with no matrix");
        let outside = || {
            named(format!(
                "layer {} lies outside its tile matrices",
                wmts.layer
            ))
        };
        // gdal clips an area from the layer to the matrices, and one from the set to the finest matrix and its limits
        let area = match (layer_area(selected.layer, contents, &set)?, set.bbox) {
            (Some(area), _) => area.intersection(&set.unlimited_union),
            (None, Some(bbox)) => bbox.intersection(&matrix_extent(finest)),
            (None, None) => Some(matrix_extent(finest)),
        }
        .ok_or_else(outside)?;
        let url_template = tile_url_template(capabilities, &selected, &set_name, &wmts.layer)?;
        let (extent, finest_first) = pyramid(&set.matrices, &area).ok_or_else(|| {
            named(format!(
                "no tile matrix of {set_name} fits gdal's pixel counts"
            ))
        })?;
        TileServiceSrc::new(
            TileOrigin::UrlTemplate(url_template),
            finest_first,
            extent,
            set.crs,
            wmts.bands,
        )
    }
}
