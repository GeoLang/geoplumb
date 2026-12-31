//! vector source and rasterizer over topoi. `VecSrc` holds a feature
//! collection resident and serves tile windows with per-level douglas-peucker
//! simplification, `Rasterize` is the cross-kind element burning features
//! into rasters

use std::collections::{BTreeMap, HashMap, HashSet};

use crate::bands::RasterBands;
use crate::caps::{
    BandDtypes, BandKinds, CapsPattern, CapsSet, Constraint, Crs, Dtype, FieldMask, RasterPattern,
    ResRange, SetField, ValueKind, VectorPattern,
};
use crate::chunk::{Chunk, RasterChunk, VectorChunk, VectorFeature, clip_geometry};
use crate::element::{Source, Transform};
use crate::error::{Error, Result};
use crate::spill::{Fnv1a, write_geometry};
use crate::window::{Bbox, GridSpec, WindowReq};
use futures::future::BoxFuture;
use serde_json::Value;
use terrano_core::Raster;
use topoi_core::geojson::{Feature, FeatureCollection, FeatureGeometry, FeatureId};
use topoi_core::{
    Coord, Envelope, GridWindow, LineString, MultiLineString, MultiPolygon, Polygon, RTree, Ring,
    rasterize, simplify,
};

/// in-memory feature source. a level simplifies whole features first
/// (douglas-peucker at the level's resolution, deterministic, so every tile
/// sees the same simplified geometry and seams stay consistent), drops
/// features smaller than a pixel, then clips to the tile window. level 0 is
/// the raw geometry
pub struct VecSrc {
    features: Vec<VectorFeature>,
    /// raw-geometry envelopes, so a tile read only clips the features that
    /// can reach it
    index: RTree,
    extent: Bbox,
    origin_x: f64,
    origin_y: f64,
    base_resolution: f64,
    crs: Crs,
}

fn whole_number_id(feature: &Feature) -> Option<u64> {
    match &feature.id {
        Some(FeatureId::Number(number)) => number.as_u64(),
        _ => None,
    }
}

fn unique_ids(features: &[Feature]) -> Vec<u64> {
    let mut used = HashSet::with_capacity(features.len());
    let mut next_free = 0;
    features
        .iter()
        .map(|feature| {
            if let Some(id) = whole_number_id(feature)
                && used.insert(id)
            {
                return id;
            }
            // gdal's OGRGeoJSONLayer::AddFeature renumbers a repeated id from the count of features before it
            next_free = next_free.max(used.len() as u64);
            while !used.insert(next_free) {
                next_free += 1;
            }
            next_free
        })
        .collect()
}

fn read_id_property(features: &mut [Feature]) {
    // gdal's GeoJSON driver takes the fid from a property named id when every value is an integer and no feature has an id
    let is_fid = features.iter().all(|feature| {
        whole_number_id(feature).is_none()
            && feature
                .properties
                .get("id")
                .is_none_or(|id| id.is_i64() || id.is_u64() || id.is_null())
    });
    if !is_fid {
        return;
    }
    for feature in features {
        feature.id = feature
            .properties
            .get("id")
            .and_then(Value::as_u64)
            .map(FeatureId::from);
    }
}

impl VecSrc {
    /// errors when no feature has geometry, there is no grid to anchor.
    /// the base resolution is the median segment length of the collection,
    /// a feature keeps its id, and one without gets its position, the next
    /// free number when that is taken
    pub fn new(collection: FeatureCollection, crs: Crs) -> Result<Self> {
        let ids = unique_ids(&collection.features);
        let features: Vec<VectorFeature> = collection
            .features
            .into_iter()
            .zip(ids)
            .filter_map(|(feature, id)| {
                Some(VectorFeature {
                    id,
                    geometry: feature.geometry?,
                    properties: feature.properties,
                })
            })
            .collect();
        let envelopes: Vec<Envelope> = features
            .iter()
            .map(|f| geometry_envelope(&f.geometry))
            .collect();
        let envelope = envelopes
            .iter()
            .copied()
            .reduce(|a, b| a.union(&b))
            .ok_or(Error::Source("empty feature collection".into()))?;
        let mut lengths: Vec<f64> = features
            .iter()
            .flat_map(|f| segment_lengths(&f.geometry))
            .filter(|l| *l > 0.0)
            .collect();
        let base_resolution = if lengths.is_empty() {
            let dim = envelope.width().max(envelope.height());
            if dim > 0.0 { dim / 1024.0 } else { 1.0 }
        } else {
            lengths.sort_by(|a, b| a.total_cmp(b));
            lengths[lengths.len() / 2]
        };
        Ok(VecSrc {
            index: RTree::new(&envelopes),
            extent: Bbox::new(
                envelope.min_x,
                envelope.min_y,
                envelope.max_x,
                envelope.max_y,
            ),
            features,
            origin_x: envelope.min_x,
            origin_y: envelope.max_y,
            base_resolution,
            crs,
        })
    }

    // cells of this size and finer read the features with every vertex
    pub fn on_grid(self, origin_x: f64, origin_y: f64, resolution: f64) -> VecSrc {
        // cells that touch an extent only at an edge are cut off, and a point on that edge burns one of them
        let margin = 1e-5 * resolution;
        let extent = self.extent;
        VecSrc {
            origin_x,
            origin_y,
            base_resolution: resolution,
            extent: Bbox::new(
                extent.min_x - margin,
                extent.min_y - margin,
                extent.max_x + margin,
                extent.max_y + margin,
            ),
            ..self
        }
    }

    pub fn from_geojson(json: &str, crs: Crs) -> Result<Self> {
        let mut collection = topoi_core::geojson::read_geojson(json)
            .map_err(|e| Error::Source(format!("geojson read: {e}")))?;
        read_id_property(&mut collection.features);
        VecSrc::new(collection, crs)
    }
}

impl Source for VecSrc {
    fn identity(&self) -> String {
        let mut digest = Fnv1a::new();
        for feature in &self.features {
            digest.update(&feature.id.to_le_bytes());
            write_geometry(&mut digest, &feature.geometry).expect("hashing never fails");
            let properties: BTreeMap<_, _> = feature.properties.iter().collect();
            for (name, value) in properties {
                digest.update(name.as_bytes());
                digest.update(value.to_string().as_bytes());
            }
        }
        format!(
            "VecSrc features={} origin_x={:?} origin_y={:?} base_resolution={:?} crs={:?} content={:016x}",
            self.features.len(),
            self.origin_x,
            self.origin_y,
            self.base_resolution,
            self.crs,
            digest.finish()
        )
    }

    fn constraint(&self) -> Constraint {
        Constraint::Produces(CapsSet::one(CapsPattern::Vector(VectorPattern {
            crs: SetField::one(self.crs.clone()),
            resolution: ResRange::at_least(self.base_resolution),
            chunk_px: SetField::Any,
        })))
    }

    fn grid(&self) -> GridSpec {
        GridSpec {
            origin_x: self.origin_x,
            origin_y: self.origin_y,
            base_resolution: self.base_resolution,
            chunk_px: 256,
            chunk_px_halving_levels: 0,
        }
    }

    fn extent(&self) -> Option<Bbox> {
        Some(self.extent)
    }

    fn read<'a>(&'a self, req: &'a WindowReq) -> BoxFuture<'a, Result<Chunk>> {
        Box::pin(async move {
            let coarse = req.resolution > self.base_resolution;
            // simplification only drops vertices, so a simplified geometry
            // sits inside its raw envelope: a feature whose raw envelope
            // misses the window cannot produce a fragment of it
            let mut candidates = self.index.search(&Envelope::new(
                req.bbox.min_x,
                req.bbox.min_y,
                req.bbox.max_x,
                req.bbox.max_y,
            ));
            // the tree hands back leaf order, and fragment order in a chunk is
            // burn order
            candidates.sort_unstable();
            let mut fragments = Vec::new();
            for f in candidates.into_iter().map(|i| &self.features[i]) {
                let simplified;
                let geometry = if coarse {
                    match simplify_geometry(&f.geometry, req.resolution) {
                        Some(g) => {
                            simplified = g;
                            &simplified
                        }
                        None => continue,
                    }
                } else {
                    &f.geometry
                };
                for geometry in clip_geometry(geometry, &req.bbox) {
                    fragments.push(VectorFeature {
                        id: f.id,
                        geometry,
                        properties: f.properties.clone(),
                    });
                }
            }
            Ok(Chunk::Vector(VectorChunk::new(
                fragments,
                req.bbox,
                req.resolution,
                self.crs.clone(),
            )))
        })
    }
}

pub struct OgrLayer {
    pub collection: FeatureCollection,
    pub crs: Option<Crs>,
    pub ogr_geometry_type: &'static str,
    pub ogr_field_types: Vec<(String, &'static str)>,
    pub extent: Option<Bbox>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OgrFlatType {
    Geometry,
    Point,
    LineString,
    Polygon,
    MultiPoint,
    MultiLineString,
    MultiPolygon,
    GeometryCollection,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct OgrType {
    pub flat: OgrFlatType,
    pub z: bool,
    pub m: bool,
}

impl OgrType {
    pub fn ogr_name(self) -> &'static str {
        // ogrinfo -json's names, a Z and an M suffix after the flat name
        const NAMES: [[&str; 4]; 8] = [
            ["Geometry", "GeometryZ", "GeometryM", "GeometryZM"],
            ["Point", "PointZ", "PointM", "PointZM"],
            ["LineString", "LineStringZ", "LineStringM", "LineStringZM"],
            ["Polygon", "PolygonZ", "PolygonM", "PolygonZM"],
            ["MultiPoint", "MultiPointZ", "MultiPointM", "MultiPointZM"],
            [
                "MultiLineString",
                "MultiLineStringZ",
                "MultiLineStringM",
                "MultiLineStringZM",
            ],
            [
                "MultiPolygon",
                "MultiPolygonZ",
                "MultiPolygonM",
                "MultiPolygonZM",
            ],
            [
                "GeometryCollection",
                "GeometryCollectionZ",
                "GeometryCollectionM",
                "GeometryCollectionZM",
            ],
        ];
        NAMES[self.flat as usize][usize::from(self.z) + 2 * usize::from(self.m)]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum OgrFieldType {
    Boolean,
    Integer,
    Integer64,
    Float32,
    Real,
    String,
}

impl OgrFieldType {
    pub fn of(value: &Value) -> Option<OgrFieldType> {
        match value {
            Value::Null => None,
            Value::Bool(_) => Some(OgrFieldType::Boolean),
            Value::Number(number) => Some(match number.as_i64() {
                Some(integer) if i32::try_from(integer).is_ok() => OgrFieldType::Integer,
                Some(_) => OgrFieldType::Integer64,
                None => OgrFieldType::Real,
            }),
            Value::String(_) | Value::Array(_) | Value::Object(_) => Some(OgrFieldType::String),
        }
    }

    pub fn ogr_name(self) -> &'static str {
        match self {
            OgrFieldType::Boolean => "Integer(Boolean)",
            OgrFieldType::Integer => "Integer",
            OgrFieldType::Integer64 => "Integer64",
            OgrFieldType::Float32 => "Real(Float32)",
            OgrFieldType::Real => "Real",
            OgrFieldType::String => "String",
        }
    }
}

pub(crate) fn property_types(features: &[VectorFeature]) -> BTreeMap<&str, OgrFieldType> {
    let mut types: BTreeMap<&str, Option<OgrFieldType>> = BTreeMap::new();
    for feature in features {
        for (name, value) in &feature.properties {
            let seen = types.entry(name.as_str()).or_default();
            // ogr's geojson driver widens a field's type in OgrFieldType's order
            *seen = (*seen).max(OgrFieldType::of(value));
        }
    }
    // ogr types a field holding only nulls as a string
    types
        .into_iter()
        .map(|(name, field_type)| (name, field_type.unwrap_or(OgrFieldType::String)))
        .collect()
}

pub(crate) fn integer_value(value: &Value) -> i64 {
    value
        .as_i64()
        .or_else(|| value.as_bool().map(i64::from))
        .expect("an integer field has only integers and booleans")
}

pub(crate) fn real_value(value: &Value) -> f64 {
    value
        .as_f64()
        .or_else(|| value.as_bool().map(f64::from))
        .expect("a real field has only numbers and booleans")
}

pub(crate) fn text_value(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

pub fn geometry_envelope(geometry: &FeatureGeometry) -> Envelope {
    let mut env = Envelope::new(
        f64::INFINITY,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NEG_INFINITY,
    );
    for c in all_coords(geometry) {
        env.min_x = env.min_x.min(c.x);
        env.min_y = env.min_y.min(c.y);
        env.max_x = env.max_x.max(c.x);
        env.max_y = env.max_y.max(c.y);
    }
    env
}

pub fn geometries_extent<'a>(
    geometries: impl Iterator<Item = &'a FeatureGeometry>,
) -> Option<Bbox> {
    // geometry_envelope gives an empty geometry an infinite envelope
    geometries
        .map(geometry_envelope)
        .filter(|envelope| envelope.min_x.is_finite())
        .reduce(|a, b| a.union(&b))
        .map(|envelope| {
            Bbox::new(
                envelope.min_x,
                envelope.min_y,
                envelope.max_x,
                envelope.max_y,
            )
        })
}

fn all_coords(geometry: &FeatureGeometry) -> Vec<Coord> {
    match geometry {
        FeatureGeometry::Point(p) => vec![p.0],
        FeatureGeometry::MultiPoint(mp) => mp.points().iter().map(|p| p.0).collect(),
        FeatureGeometry::LineString(l) => l.coords().to_vec(),
        FeatureGeometry::MultiLineString(mls) => mls
            .linestrings()
            .iter()
            .flat_map(|l| l.coords().iter().copied())
            .collect(),
        FeatureGeometry::Polygon(p) => polygon_coords(p),
        FeatureGeometry::MultiPolygon(mp) => {
            mp.polygons().iter().flat_map(polygon_coords).collect()
        }
        FeatureGeometry::GeometryCollection(members) => {
            members.iter().flat_map(all_coords).collect()
        }
    }
}

fn polygon_coords(p: &Polygon) -> Vec<Coord> {
    let mut coords = p.exterior().coords().to_vec();
    for hole in p.interiors() {
        coords.extend_from_slice(hole.coords());
    }
    coords
}

fn segment_lengths(geometry: &FeatureGeometry) -> Vec<f64> {
    let rings: Vec<&[Coord]> = match geometry {
        FeatureGeometry::Point(_) | FeatureGeometry::MultiPoint(_) => Vec::new(),
        FeatureGeometry::LineString(l) => vec![l.coords()],
        FeatureGeometry::MultiLineString(mls) => {
            mls.linestrings().iter().map(|l| l.coords()).collect()
        }
        FeatureGeometry::Polygon(p) => polygon_rings(p),
        FeatureGeometry::MultiPolygon(mp) => mp.polygons().iter().flat_map(polygon_rings).collect(),
        FeatureGeometry::GeometryCollection(members) => {
            return members.iter().flat_map(segment_lengths).collect();
        }
    };
    rings
        .iter()
        .flat_map(|coords| coords.windows(2).map(|w| w[0].distance_to(&w[1])))
        .collect()
}

fn polygon_rings(p: &Polygon) -> Vec<&[Coord]> {
    let mut rings = vec![p.exterior().coords()];
    rings.extend(p.interiors().iter().map(|r| r.coords()));
    rings
}

pub(crate) fn window_fragments(
    features: Vec<VectorFeature>,
    req: &WindowReq,
    base_resolution: f64,
) -> Vec<VectorFeature> {
    let coarse = req.resolution > base_resolution;
    let mut fragments = Vec::new();
    for feature in features {
        let geometry = if coarse {
            match simplify_geometry(&feature.geometry, req.resolution) {
                Some(geometry) => geometry,
                None => continue,
            }
        } else {
            feature.geometry
        };
        for geometry in clip_geometry(&geometry, &req.bbox) {
            fragments.push(VectorFeature {
                id: feature.id,
                geometry,
                properties: feature.properties.clone(),
            });
        }
    }
    fragments.sort_by_key(|fragment| fragment.id);
    fragments
}

/// simplify whole features for a ladder level, dropping features smaller
/// than a pixel. points and multipoints are exempt from the drop, and a
/// collection is measured whole, so a small member rides along with a big one
pub(crate) fn simplify_geometry(
    geometry: &FeatureGeometry,
    resolution: f64,
) -> Option<FeatureGeometry> {
    if !matches!(
        geometry,
        FeatureGeometry::Point(_) | FeatureGeometry::MultiPoint(_)
    ) {
        let env = geometry_envelope(geometry);
        if env.width().max(env.height()) < resolution {
            return None;
        }
    }
    simplify_parts(geometry, resolution)
}

fn simplify_parts(geometry: &FeatureGeometry, resolution: f64) -> Option<FeatureGeometry> {
    match geometry {
        FeatureGeometry::Point(p) => Some(FeatureGeometry::Point(*p)),
        FeatureGeometry::MultiPoint(mp) => Some(FeatureGeometry::MultiPoint(mp.clone())),
        FeatureGeometry::LineString(l) => Some(FeatureGeometry::LineString(LineString::new(
            simplify(l.coords(), resolution),
        ))),
        FeatureGeometry::MultiLineString(mls) => {
            let lines = mls
                .linestrings()
                .iter()
                .map(|l| LineString::new(simplify(l.coords(), resolution)))
                .collect();
            Some(FeatureGeometry::MultiLineString(MultiLineString::new(
                lines,
            )))
        }
        FeatureGeometry::Polygon(p) => {
            simplify_polygon(p, resolution).map(FeatureGeometry::Polygon)
        }
        FeatureGeometry::MultiPolygon(mp) => {
            let polys: Vec<Polygon> = mp
                .polygons()
                .iter()
                .filter_map(|p| simplify_polygon(p, resolution))
                .collect();
            (!polys.is_empty()).then(|| FeatureGeometry::MultiPolygon(MultiPolygon::new(polys)))
        }
        FeatureGeometry::GeometryCollection(members) => {
            let kept: Vec<FeatureGeometry> = members
                .iter()
                .filter_map(|m| simplify_parts(m, resolution))
                .collect();
            (!kept.is_empty()).then_some(FeatureGeometry::GeometryCollection(kept))
        }
    }
}

fn simplify_polygon(p: &Polygon, resolution: f64) -> Option<Polygon> {
    // a closed ring degenerates below 4 coords (first == last), drop it
    let exterior = simplify(p.exterior().coords(), resolution);
    if exterior.len() < 4 {
        return None;
    }
    let holes = p
        .interiors()
        .iter()
        .filter_map(|h| {
            let c = simplify(h.coords(), resolution);
            (c.len() >= 4).then(|| Ring::new(c))
        })
        .collect();
    Some(Polygon::new(Ring::new(exterior), holes))
}

/// what `Rasterize` burns per feature: a constant, or a numeric property
/// looked up by name (features without it are skipped)
#[derive(Debug)]
pub enum Burn {
    Constant(f64),
    Property(String),
}

/// vector in, single-band raster out. no halo: the coverage rules are
/// preserved under clipping at pixel-aligned tile edges, so the input
/// window equals the output window
pub struct Rasterize {
    pub burn: Burn,
}

impl Rasterize {
    fn value(&self, properties: &HashMap<String, Value>) -> Option<f64> {
        match &self.burn {
            Burn::Constant(v) => Some(*v),
            Burn::Property(name) => properties.get(name).and_then(|v| v.as_f64()),
        }
    }
}

impl Transform for Rasterize {
    fn identity(&self) -> String {
        format!("Rasterize burn={:?}", self.burn)
    }

    fn constraint(&self) -> Constraint {
        Constraint::Derived {
            input: CapsSet::one(CapsPattern::Vector(VectorPattern::default())),
            passthrough: FieldMask {
                crs: true,
                chunk_px: true,
                dtypes: false,
                bands: false,
                resolution: false,
                value_kinds: false,
                masked: false,
            },
            output: CapsPattern::Raster(RasterPattern {
                dtypes: SetField::one(BandDtypes::from(Dtype::F64)),
                bands: SetField::one(1),
                value_kinds: SetField::one(BandKinds::from(ValueKind::Categorical)),
                ..RasterPattern::default()
            }),
        }
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(*out)
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let input = input.vector()?;
        let res = out.resolution;
        let cols = (out.bbox.width() / res).round() as usize;
        let rows = (out.bbox.height() / res).round() as usize;
        let shapes: Vec<(FeatureGeometry, f64)> = input
            .features
            .iter()
            .filter_map(|f| self.value(&f.properties).map(|v| (f.geometry.clone(), v)))
            .collect();
        // topoi burns bottom-up rows, flip into the raster order
        let window = GridWindow {
            origin_x: out.bbox.min_x,
            origin_y: out.bbox.min_y,
            width: cols,
            height: rows,
            cell_size: res,
        };
        let grid = rasterize(&shapes, &window);
        let mut data = vec![f64::NAN; cols * rows];
        for row in 0..rows {
            let src = (rows - 1 - row) * cols;
            data[row * cols..(row + 1) * cols].copy_from_slice(&grid[src..src + cols]);
        }
        let band = Raster::from_vec(cols, rows, data, res, f64::NAN).expect("rasterize dims");
        Ok(Chunk::Raster(RasterChunk {
            bands: RasterBands::from_rasters(vec![band]).expect("single band"),
            bbox: out.bbox,
            resolution: res,
            crs: input.crs.clone(),
        }))
    }
}
