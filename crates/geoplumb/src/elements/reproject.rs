use std::borrow::Cow;

use crate::bands::RasterBands;
use crate::caps::{
    BandKinds, Caps, CapsPattern, CapsSet, Constraint, Crs, FieldMask, RasterPattern, SetField,
    VectorPattern,
};
use crate::chunk::{Chunk, RasterChunk, VectorChunk, VectorFeature, clip_geometry};
use crate::element::Transform;
use crate::error::{Error, Result};
use crate::resample::{OutputGrid, resampled_band};
use crate::window::{Bbox, GridSpec, WindowReq};
use projicio_core::Coord3d;
use topoi_core::geojson::FeatureGeometry;
use topoi_core::{
    Coord, LineString, MultiLineString, MultiPoint, MultiPolygon, Point, Polygon, Ring,
};

pub struct Reproject {
    to: Crs,
    output_anchor: Option<GridAnchor>,
    configured: Option<ConfiguredReprojection>,
}

struct ConfiguredReprojection {
    kind: ReprojectedKind,
    forward: projicio_core::Transform,
    inverse: projicio_core::Transform,
}

enum ReprojectedKind {
    Raster { value_kinds: BandKinds },
    Vector { latitude_band: Option<LatitudeBand> },
}

#[derive(Clone, Copy)]
struct LatitudeBand {
    south: f64,
    north: f64,
}

// epsg 3857's area of use ends where web mercator y reaches the half width of its square
const WEB_MERCATOR_MAX_LATITUDE: f64 = 85.051_128_779_806_59;

fn latitude_band(from: &Crs, to: &Crs) -> Result<Option<LatitudeBand>> {
    let geographic = from.is_geographic()?;
    // projicio's web mercator puts the poles far outside its square
    Ok(
        (geographic && *to == Crs::web_mercator()).then_some(LatitudeBand {
            south: -WEB_MERCATOR_MAX_LATITUDE,
            north: WEB_MERCATOR_MAX_LATITUDE,
        }),
    )
}

fn reproject_constraint(crs: SetField<Crs>) -> Constraint {
    Constraint::AnyOf(vec![
        Constraint::Derived {
            input: CapsSet::any_raster(),
            passthrough: FieldMask::without_crs_resolution(),
            output: CapsPattern::Raster(RasterPattern {
                crs: crs.clone(),
                ..RasterPattern::default()
            }),
        },
        Constraint::Derived {
            input: CapsSet::any_vector(),
            passthrough: FieldMask::without_crs_resolution(),
            output: CapsPattern::Vector(VectorPattern {
                crs,
                ..VectorPattern::default()
            }),
        },
    ])
}

#[derive(Clone, Copy)]
struct GridAnchor {
    origin_x: f64,
    origin_y: f64,
    base_resolution: f64,
}

impl Reproject {
    pub fn new(to: Crs) -> Self {
        Reproject {
            to,
            output_anchor: None,
            configured: None,
        }
    }

    pub fn onto_grid(to: Crs, origin_x: f64, origin_y: f64, base_resolution: f64) -> Self {
        Reproject {
            output_anchor: Some(GridAnchor {
                origin_x,
                origin_y,
                base_resolution,
            }),
            ..Reproject::new(to)
        }
    }

    /// auto-plug template: like `constraint` but with the target crs left
    /// free, so the solver retargets it to whatever the demanding side needs
    pub fn adapter() -> crate::element::Adapter {
        crate::element::Adapter {
            template: reproject_constraint(SetField::Any),
            build: Box::new(|target| {
                let crs = match target {
                    CapsPattern::Raster(raster) => &raster.crs,
                    CapsPattern::Vector(vector) => &vector.crs,
                    CapsPattern::PointCloud(_) | CapsPattern::Tensor(_) => return None,
                };
                let SetField::OneOf(crss) = crs else {
                    return None;
                };
                Some(Box::new(Reproject::new(crss[0].clone())))
            }),
        }
    }

    fn configured(&self) -> &ConfiguredReprojection {
        self.configured.as_ref().expect("configured")
    }
}

/// envelope of a bbox through a point transform, corners plus edge
/// midpoints so curved edges do not clip
fn envelope(t: &projicio_core::Transform, b: &Bbox) -> Result<Bbox> {
    let xs = [b.min_x, (b.min_x + b.max_x) / 2.0, b.max_x];
    let ys = [b.min_y, (b.min_y + b.max_y) / 2.0, b.max_y];
    let mut pts = Vec::with_capacity(8);
    for x in xs {
        for y in ys {
            if x == xs[1] && y == ys[1] {
                continue;
            }
            pts.push(Coord3d::new(x, y, 0.0));
        }
    }
    let out = t
        .convert_batch(&pts)
        .map_err(|e| Error::Projection(e.to_string()))?;
    let mut env = Bbox::new(
        f64::INFINITY,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NEG_INFINITY,
    );
    for Coord3d { x, y, .. } in out {
        env.min_x = env.min_x.min(x);
        env.min_y = env.min_y.min(y);
        env.max_x = env.max_x.max(x);
        env.max_y = env.max_y.max(y);
    }
    Ok(env)
}

/// ground distance a `step` at (x, y) maps to under `t`, the local scale
/// factor that rescales a resolution across the projection
pub(crate) fn local_scale(t: &projicio_core::Transform, x: f64, y: f64, step: f64) -> f64 {
    match (
        t.convert(Coord3d::new(x, y, 0.0)),
        t.convert(Coord3d::new(x + step, y, 0.0)),
    ) {
        (Ok(start), Ok(end)) => (end.x - start.x).hypot(end.y - start.y).max(1e-12),
        _ => step,
    }
}

/// the source window a warp reads to fill `bbox` at `resolution`: the
/// inverse-projected envelope widened for the bilinear kernel, and the
/// source resolution the local scale factor asks for
pub(crate) fn inverse_window(
    inverse: &projicio_core::Transform,
    bbox: &Bbox,
    resolution: f64,
) -> (Bbox, f64) {
    let cx = (bbox.min_x + bbox.max_x) / 2.0;
    let cy = (bbox.min_y + bbox.max_y) / 2.0;
    let source_resolution = local_scale(inverse, cx, cy, resolution);
    let env = envelope(inverse, bbox).unwrap_or(*bbox);
    (env.expand(2.0 * source_resolution), source_resolution)
}

pub(crate) fn warp_to_grid(
    input: &RasterChunk,
    out: &WindowReq,
    inverse: &projicio_core::Transform,
    to: &Crs,
    value_kinds: &BandKinds,
) -> Result<RasterChunk> {
    let res = out.resolution;
    let cols = (out.bbox.width() / res).round() as usize;
    let rows = (out.bbox.height() / res).round() as usize;
    let mut centers = Vec::with_capacity(cols * rows);
    for row in 0..rows {
        for col in 0..cols {
            centers.push(Coord3d::new(
                out.bbox.min_x + (col as f64 + 0.5) * res,
                out.bbox.max_y - (row as f64 + 0.5) * res,
                0.0,
            ));
        }
    }
    let src_pts = inverse
        .convert_batch(&centers)
        .map_err(|e| Error::Projection(e.to_string()))?;
    let center_x = (out.bbox.min_x + out.bbox.max_x) / 2.0;
    let center_y = (out.bbox.min_y + out.bbox.max_y) / 2.0;
    let grid = OutputGrid {
        cols,
        rows,
        cell_size: res,
        cell_size_in_input_crs: local_scale(inverse, center_x, center_y, res),
    };
    let bands = input
        .bands
        .bands()
        .iter()
        .enumerate()
        .map(|(bi, band)| {
            resampled_band(band, value_kinds.band(bi), input, &grid, |index| {
                (src_pts[index].x, src_pts[index].y)
            })
        })
        .collect();
    Ok(RasterChunk {
        bands: RasterBands::new(bands)?,
        bbox: out.bbox,
        resolution: res,
        crs: to.clone(),
    })
}

/// canonical grid anchors for the common target crs, else the projected
/// input origin
fn canonical_origin(crs: &Crs, projected_input_origin: (f64, f64)) -> (f64, f64) {
    if *crs == Crs::web_mercator() {
        return (-20037508.342789244, 20037508.342789244);
    }
    if *crs == Crs::wgs84() {
        return (-180.0, 90.0);
    }
    projected_input_origin
}

impl Transform for Reproject {
    fn identity(&self) -> String {
        match self.output_anchor {
            None => format!("Reproject to={:?}", self.to),
            Some(anchor) => format!(
                "Reproject to={:?} grid={},{},{}",
                self.to, anchor.origin_x, anchor.origin_y, anchor.base_resolution
            ),
        }
    }

    fn constraint(&self) -> Constraint {
        reproject_constraint(SetField::one(self.to.clone()))
    }

    fn configure(&mut self, input: &Caps, output: &Caps) -> Result<()> {
        let from = input.crs();
        let to = output.crs();
        let kind = match input {
            Caps::Raster(raster) => ReprojectedKind::Raster {
                value_kinds: raster.value_kinds.clone(),
            },
            Caps::Vector(_) => ReprojectedKind::Vector {
                latitude_band: latitude_band(from, to)?,
            },
            other => {
                unreachable!("negotiation hands a reproject raster or vector caps, got {other:?}")
            }
        };
        let mk = |a: &Crs, b: &Crs| {
            projicio_core::Transform::new(&a.transform_input(), &b.transform_input())
                .map_err(|e| Error::Projection(e.to_string()))
        };
        self.configured = Some(ConfiguredReprojection {
            kind,
            forward: mk(from, to)?,
            inverse: mk(to, from)?,
        });
        Ok(())
    }

    fn output_grid(&self, input: &GridSpec) -> GridSpec {
        if let Some(anchor) = self.output_anchor {
            return GridSpec {
                origin_x: anchor.origin_x,
                origin_y: anchor.origin_y,
                base_resolution: anchor.base_resolution,
                chunk_px: input.chunk_px,
            };
        }
        let configured = self.configured();
        // a vector base resolution is a segment length and can be degrees
        // wide, so a thousand-cell probe walks off the projection's domain
        let probe_cells = match configured.kind {
            ReprojectedKind::Raster { .. } => 1000.0,
            ReprojectedKind::Vector { .. } => 1.0,
        };
        projected_grid(&configured.forward, &self.to, input, probe_cells)
    }

    fn plan(&self, out: &WindowReq) -> WindowReq {
        let (bbox, resolution) =
            inverse_window(&self.configured().inverse, &out.bbox, out.resolution);
        out.with_window(bbox, resolution)
    }

    fn spread(&self, dirty: &Bbox, resolution: f64) -> Bbox {
        envelope(&self.configured().forward, dirty)
            .map(|e| e.expand(2.0 * resolution))
            .unwrap_or(*dirty)
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let configured = self.configured();
        match &configured.kind {
            ReprojectedKind::Raster { value_kinds } => warp_to_grid(
                input.raster()?,
                out,
                &configured.inverse,
                &self.to,
                value_kinds,
            )
            .map(Chunk::Raster),
            ReprojectedKind::Vector { latitude_band } => project_features(
                input.vector()?,
                out,
                &configured.forward,
                *latitude_band,
                &self.to,
            )
            .map(Chunk::Vector),
        }
    }
}

fn projected_grid(
    forward: &projicio_core::Transform,
    to: &Crs,
    input: &GridSpec,
    probe_cells: f64,
) -> GridSpec {
    let cx = input.origin_x + probe_cells * input.base_resolution;
    let cy = input.origin_y - probe_cells * input.base_resolution;
    let origin = forward
        .convert(Coord3d::new(input.origin_x, input.origin_y, 0.0))
        .map_or((input.origin_x, input.origin_y), |origin| {
            (origin.x, origin.y)
        });
    let (origin_x, origin_y) = canonical_origin(to, origin);
    GridSpec {
        origin_x,
        origin_y,
        base_resolution: local_scale(forward, cx, cy, input.base_resolution),
        chunk_px: input.chunk_px,
    }
}

fn project_features(
    input: &VectorChunk,
    out: &WindowReq,
    forward: &projicio_core::Transform,
    latitude_band: Option<LatitudeBand>,
    to: &Crs,
) -> Result<VectorChunk> {
    let reaching_past_band =
        latitude_band.filter(|band| input.bbox.min_y < band.south || input.bbox.max_y > band.north);
    let inside: Vec<(&VectorFeature, Cow<'_, FeatureGeometry>)> = match reaching_past_band {
        None => input
            .features
            .iter()
            .map(|f| (f, Cow::Borrowed(&f.geometry)))
            .collect(),
        Some(band) => {
            let band_bbox = Bbox::new(
                input.bbox.min_x,
                input.bbox.min_y.max(band.south),
                input.bbox.max_x,
                input.bbox.max_y.min(band.north),
            );
            if band_bbox.min_y >= band_bbox.max_y {
                Vec::new()
            } else {
                input
                    .features
                    .iter()
                    .flat_map(|f| {
                        clip_geometry(&f.geometry, &band_bbox)
                            .into_iter()
                            .map(move |g| (f, Cow::Owned(g)))
                    })
                    .collect()
            }
        }
    };
    let mut coords = Vec::new();
    for (_, geometry) in &inside {
        collect_coords(geometry, &mut coords);
    }
    // vertices only, no densification, the same trade geodukt's reproject makes
    let projected = forward
        .convert_batch(&coords)
        .map_err(|e| Error::Projection(e.to_string()))?;
    let mut src = projected
        .into_iter()
        .map(|point| Coord::new(point.x, point.y));
    let mut features = Vec::new();
    for (f, geometry) in &inside {
        let geometry = rebuild(geometry, &mut src);
        for geometry in clip_geometry(&geometry, &out.bbox) {
            features.push(VectorFeature {
                id: f.id,
                geometry,
                properties: f.properties.clone(),
            });
        }
    }
    Ok(VectorChunk::new(
        features,
        out.bbox,
        out.resolution,
        to.clone(),
    ))
}

pub(crate) fn project_geometry(
    geometry: &FeatureGeometry,
    transform: &projicio_core::Transform,
) -> Result<FeatureGeometry> {
    let mut coords = Vec::new();
    collect_coords(geometry, &mut coords);
    let projected = transform
        .convert_batch(&coords)
        .map_err(|e| Error::Projection(e.to_string()))?;
    let mut src = projected
        .into_iter()
        .map(|point| Coord::new(point.x, point.y));
    Ok(rebuild(geometry, &mut src))
}

fn flat_point(c: &Coord) -> Coord3d {
    Coord3d::new(c.x, c.y, 0.0)
}

fn collect_coords(geometry: &FeatureGeometry, out: &mut Vec<Coord3d>) {
    match geometry {
        FeatureGeometry::Point(p) => out.push(flat_point(&p.0)),
        FeatureGeometry::MultiPoint(mp) => out.extend(mp.points().iter().map(|p| flat_point(&p.0))),
        FeatureGeometry::LineString(l) => out.extend(l.coords().iter().map(flat_point)),
        FeatureGeometry::MultiLineString(mls) => {
            for l in mls.linestrings() {
                out.extend(l.coords().iter().map(flat_point));
            }
        }
        FeatureGeometry::Polygon(p) => collect_polygon(p, out),
        FeatureGeometry::MultiPolygon(mp) => {
            for p in mp.polygons() {
                collect_polygon(p, out);
            }
        }
        FeatureGeometry::GeometryCollection(members) => {
            for m in members {
                collect_coords(m, out);
            }
        }
    }
}

fn collect_polygon(p: &Polygon, out: &mut Vec<Coord3d>) {
    out.extend(p.exterior().coords().iter().map(flat_point));
    for hole in p.interiors() {
        out.extend(hole.coords().iter().map(flat_point));
    }
}

/// rebuild a geometry from projected coordinates, walking exactly the order
/// `collect_coords` wrote them in
fn rebuild(geometry: &FeatureGeometry, src: &mut impl Iterator<Item = Coord>) -> FeatureGeometry {
    let mut take = |n: usize| -> Vec<Coord> { src.take(n).collect() };
    match geometry {
        FeatureGeometry::Point(_) => FeatureGeometry::Point(Point(take(1)[0])),
        FeatureGeometry::MultiPoint(mp) => FeatureGeometry::MultiPoint(MultiPoint::new(
            take(mp.points().len()).into_iter().map(Point).collect(),
        )),
        FeatureGeometry::LineString(l) => {
            FeatureGeometry::LineString(LineString::new(take(l.coords().len())))
        }
        FeatureGeometry::MultiLineString(mls) => {
            FeatureGeometry::MultiLineString(MultiLineString::new(
                mls.linestrings()
                    .iter()
                    .map(|l| LineString::new(take(l.coords().len())))
                    .collect(),
            ))
        }
        FeatureGeometry::Polygon(p) => FeatureGeometry::Polygon(rebuild_polygon(p, src)),
        FeatureGeometry::MultiPolygon(mp) => FeatureGeometry::MultiPolygon(MultiPolygon::new(
            mp.polygons()
                .iter()
                .map(|p| rebuild_polygon(p, src))
                .collect(),
        )),
        FeatureGeometry::GeometryCollection(members) => {
            FeatureGeometry::GeometryCollection(members.iter().map(|m| rebuild(m, src)).collect())
        }
    }
}

fn rebuild_polygon(p: &Polygon, src: &mut impl Iterator<Item = Coord>) -> Polygon {
    let exterior = Ring::new(src.take(p.exterior().coords().len()).collect());
    let holes = p
        .interiors()
        .iter()
        .map(|h| Ring::new(src.take(h.coords().len()).collect()))
        .collect();
    Polygon::new(exterior, holes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::caps::{ResRange, VectorCaps};

    // EPSG:32632 without its code, under another name
    const RENAMED_UTM_32N_WKT: &str = r#"PROJCS["utm 32 north, renamed",GEOGCS["WGS 84",DATUM["WGS_1984",SPHEROID["WGS 84",6378137,298.257223563]],PRIMEM["Greenwich",0],UNIT["degree",0.0174532925199433]],PROJECTION["Transverse_Mercator"],PARAMETER["latitude_of_origin",0],PARAMETER["central_meridian",9],PARAMETER["scale_factor",0.9996],PARAMETER["false_easting",500000],PARAMETER["false_northing",0],UNIT["metre",1],AXIS["Easting",EAST],AXIS["Northing",NORTH]]"#;

    fn reprojected_to_wgs84(from: Crs, point: Point) -> Coord {
        let caps = |crs: Crs| {
            Caps::Vector(VectorCaps {
                crs,
                resolution: ResRange::ANY,
                chunk_px: 256,
            })
        };
        let mut reproject = Reproject::new(Crs::wgs84());
        reproject
            .configure(&caps(from.clone()), &caps(Crs::wgs84()))
            .unwrap();
        let input = Chunk::Vector(VectorChunk::new(
            vec![VectorFeature {
                id: 0,
                geometry: FeatureGeometry::Point(point),
                properties: Default::default(),
            }],
            Bbox::new(0.0, 0.0, 1e6, 1e7),
            1.0,
            from,
        ));
        let out = WindowReq {
            bbox: Bbox::new(-180.0, -90.0, 180.0, 90.0),
            resolution: 0.001,
            time: None,
        };
        let output = reproject
            .compute(&out, &input)
            .unwrap()
            .into_vector()
            .unwrap();
        assert_eq!(output.crs, Crs::wgs84());
        let [feature] = &output.features[..] else {
            panic!("{} features came out", output.features.len());
        };
        let FeatureGeometry::Point(Point(coord)) = &feature.geometry else {
            panic!("the point came out as {:?}", feature.geometry);
        };
        *coord
    }

    #[test]
    fn a_crs_without_a_code_reprojects_like_the_epsg_code_it_matches() {
        let renamed = Crs::parse(RENAMED_UTM_32N_WKT).unwrap();
        assert_eq!(renamed.epsg(), None);
        for point in [
            Point::new(500_000.0, 5_190_000.0),
            Point::new(712_345.6, 4_321_987.6),
        ] {
            let with_code = reprojected_to_wgs84(Crs::from_epsg(32632).unwrap(), point);
            let without_code = reprojected_to_wgs84(renamed.clone(), point);
            assert!(
                (with_code.x - without_code.x).abs() < 1e-9
                    && (with_code.y - without_code.y).abs() < 1e-9,
                "{point:?} goes to {with_code:?} from EPSG:32632, {without_code:?} from {renamed}"
            );
        }
    }
}
