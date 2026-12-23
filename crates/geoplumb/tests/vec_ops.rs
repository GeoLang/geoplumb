//! window-local vector to vector elements plus the dissolve at the pull
//! boundary: fragments merged back per feature, filter, schema map and clip
//! semantics with the chunked-equals-whole invariant, and the reproject
//! on vector links, explicit or spliced by the solver

use geoplumb::caps::{
    CapsPattern, CapsSet, Constraint, SetField, ValueKind, VectorCaps, VectorPattern,
};
use geoplumb::element::Transform;
use geoplumb::elements::{
    Expression, RasterSrc, Reproject, VecClip, VecExpression, VecFilter, VecSchema, VecSrc,
    WhereClause, project_geometry,
};
use geoplumb::{Bbox, Caps, Chunk, Crs, Engine, Graph, InputArea, VectorChunk, WindowReq};
use projicio_core::Coord3d;
use serde_json::json;
use std::collections::HashMap;
use terrano_core::{BandedRaster, Raster};
use topoi_core::geojson::{Feature, FeatureCollection, FeatureGeometry};
use topoi_core::{Coord, LineString, MultiPoint, MultiPolygon, Point, Polygon, Ring};

/// vertices one unit apart along each edge, axis-aligned edges only. every
/// coordinate stays an integer, so the source's base resolution is exactly
/// 1.0 and no clip or stitch step can round
fn along(corners: &[(f64, f64)]) -> Vec<Coord> {
    let mut out = Vec::new();
    for w in corners.windows(2) {
        let (a, b) = (w[0], w[1]);
        // signum of zero is one, so an axis with no travel needs its own case
        let unit = |d: f64| if d == 0.0 { 0.0 } else { d.signum() };
        let (dx, dy) = (unit(b.0 - a.0), unit(b.1 - a.1));
        let steps = ((b.0 - a.0).abs() + (b.1 - a.1).abs()).round() as usize;
        for s in 0..steps {
            out.push(Coord::new(a.0 + dx * s as f64, a.1 + dy * s as f64));
        }
    }
    let last = *corners.last().expect("corners");
    out.push(Coord::new(last.0, last.1));
    out
}

fn rect(min_x: f64, min_y: f64, max_x: f64, max_y: f64) -> Ring {
    Ring::new(along(&[
        (min_x, min_y),
        (max_x, min_y),
        (max_x, max_y),
        (min_x, max_y),
        (min_x, min_y),
    ]))
}

fn props(pairs: &[(&str, serde_json::Value)]) -> HashMap<String, serde_json::Value> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_string(), v.clone()))
        .collect()
}

/// the grid is anchored at (0, 32) with 8-unit tiles, so the zone polygon
/// covers 3x3 tiles, its hole straddles the x=8 and y=16 seams, the road
/// crosses x=8 at one of its own vertices, the scatter lands in three tiles
/// and the patch sits inside a single tile
fn collection() -> FeatureCollection {
    let zone = Polygon::new(
        rect(0.0, 8.0, 24.0, 32.0),
        vec![rect(6.0, 14.0, 10.0, 18.0)],
    );
    let road = LineString::new(along(&[(2.0, 12.0), (14.0, 12.0)]));
    let scatter = MultiPoint::new(vec![
        Point::new(1.5, 30.5),
        Point::new(9.5, 30.5),
        Point::new(17.5, 10.5),
    ]);
    let patch = Polygon::new(rect(17.0, 2.0, 22.0, 6.0), vec![]);
    FeatureCollection {
        features: vec![
            feature(
                FeatureGeometry::Polygon(zone),
                props(&[("kind", json!("zone")), ("v", json!(3))]),
            ),
            feature(
                FeatureGeometry::LineString(road),
                props(&[("kind", json!("road")), ("v", json!(9))]),
            ),
            feature(
                FeatureGeometry::MultiPoint(scatter),
                props(&[("kind", json!("poi")), ("v", json!(5))]),
            ),
            feature(
                FeatureGeometry::Polygon(patch),
                props(&[("kind", json!("zone")), ("v", json!(1))]),
            ),
        ],
    }
}

fn feature(geometry: FeatureGeometry, properties: HashMap<String, serde_json::Value>) -> Feature {
    Feature {
        id: None,
        geometry: Some(geometry),
        properties,
    }
}

fn src() -> VecSrc {
    VecSrc::new(collection(), Crs::wgs84()).unwrap()
}

const WINDOW: Bbox = Bbox {
    min_x: 0.0,
    min_y: 0.0,
    max_x: 24.0,
    max_y: 32.0,
};

/// vector identity that narrows the negotiated chunk size, so the tiles are
/// small enough for features to straddle seams
struct VecChunks(u32);

impl Transform for VecChunks {
    fn identity(&self) -> String {
        format!("VecChunks chunk_px={}", self.0)
    }

    fn constraint(&self) -> Constraint {
        Constraint::Identity(CapsSet::one(CapsPattern::Vector(VectorPattern {
            chunk_px: SetField::one(self.0),
            ..VectorPattern::default()
        })))
    }

    fn plan(&self, out: &WindowReq) -> geoplumb::Result<WindowReq> {
        Ok(*out)
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> geoplumb::Result<Chunk> {
        Ok(Chunk::Vector(input.vector()?.crop_to(&out.bbox)))
    }
}

fn coords_of(geometry: &FeatureGeometry) -> Vec<Coord> {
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
            members.iter().flat_map(coords_of).collect()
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

/// id, geometry kind and exact coordinate bits, the comparison key for the
/// chunked-equals-whole checks
type Fingerprint = (u64, &'static str, Vec<(u64, u64)>);

fn fingerprint(chunk: &VectorChunk) -> Vec<Fingerprint> {
    chunk
        .features
        .iter()
        .map(|f| {
            let kind = match &f.geometry {
                FeatureGeometry::Point(_) => "point",
                FeatureGeometry::MultiPoint(_) => "multipoint",
                FeatureGeometry::LineString(_) => "linestring",
                FeatureGeometry::MultiLineString(_) => "multilinestring",
                FeatureGeometry::Polygon(_) => "polygon",
                FeatureGeometry::MultiPolygon(_) => "multipolygon",
                FeatureGeometry::GeometryCollection(_) => "collection",
            };
            let bits = coords_of(&f.geometry)
                .iter()
                .map(|c| (c.x.to_bits(), c.y.to_bits()))
                .collect();
            (f.id, kind, bits)
        })
        .collect()
}

fn polygon_area(geometry: &FeatureGeometry) -> f64 {
    match geometry {
        FeatureGeometry::Polygon(p) => p.area(),
        FeatureGeometry::MultiPolygon(mp) => mp.area(),
        _ => 0.0,
    }
}

/// pull the whole window at base resolution off a graph whose vector link
/// is tiled at `chunk_px`
async fn pull_window(chunk_px: u32) -> VectorChunk {
    let mut g = Graph::new();
    let vec = g.add_source(Box::new(src()));
    g.add_transform(vec, Box::new(VecChunks(chunk_px)));
    let engine = Engine::new(g, 64 << 20).unwrap();
    assert_eq!(engine.grid(vec).base_resolution, 1.0);
    engine
        .pull(
            vec,
            WindowReq {
                bbox: WINDOW,
                resolution: 1.0,
                time: None,
            },
        )
        .await
        .unwrap()
        .into_vector()
        .unwrap()
}

/// an anchor polygon fixing the grid at (0, 32) plus three lines that lie
/// exactly on a seam: one on the interior x=8 seam, one along the
/// envelope's east edge, one along its south edge
fn seam_collection() -> FeatureCollection {
    FeatureCollection {
        features: vec![
            feature(
                FeatureGeometry::Polygon(Polygon::new(rect(0.0, 8.0, 16.0, 32.0), vec![])),
                props(&[("kind", json!("anchor"))]),
            ),
            feature(
                FeatureGeometry::LineString(LineString::new(along(&[(8.0, 12.0), (8.0, 28.0)]))),
                props(&[("kind", json!("seam"))]),
            ),
            feature(
                FeatureGeometry::LineString(LineString::new(along(&[(16.0, 12.0), (16.0, 28.0)]))),
                props(&[("kind", json!("east"))]),
            ),
            feature(
                FeatureGeometry::LineString(LineString::new(along(&[(2.0, 8.0), (14.0, 8.0)]))),
                props(&[("kind", json!("south"))]),
            ),
        ],
    }
}

async fn seam_pull(window: Bbox) -> VectorChunk {
    let mut g = Graph::new();
    let vec = g.add_source(Box::new(
        VecSrc::new(seam_collection(), Crs::wgs84()).unwrap(),
    ));
    g.add_transform(vec, Box::new(VecChunks(8)));
    let engine = Engine::new(g, 64 << 20).unwrap();
    assert_eq!(engine.grid(vec).base_resolution, 1.0);
    assert_eq!(engine.grid(vec).origin_x, 0.0);
    assert_eq!(engine.grid(vec).origin_y, 32.0);
    engine
        .pull(
            vec,
            WindowReq {
                bbox: window,
                resolution: 1.0,
                time: None,
            },
        )
        .await
        .unwrap()
        .into_vector()
        .unwrap()
}

fn one_line(chunk: &VectorChunk, id: u64) -> Vec<Coord> {
    let merged = chunk.dissolve();
    let feature = merged
        .features
        .iter()
        .find(|f| f.id == id)
        .unwrap_or_else(|| panic!("feature {id} is missing from the pull"));
    match &feature.geometry {
        FeatureGeometry::LineString(l) => l.coords().to_vec(),
        other => panic!("feature {id} came back as {other:?}, not one linestring"),
    }
}

/// a line lying along a seam is inside both neighbouring tiles as far as
/// rect clipping is concerned, so without the membership rule it comes back
/// doubled: two identical parts the stitch cannot join head to tail
#[tokio::test]
async fn a_line_on_an_interior_seam_is_not_duplicated() {
    let pulled = seam_pull(Bbox::new(0.0, 8.0, 16.0, 32.0)).await;
    assert_eq!(
        pulled.features.iter().filter(|f| f.id == 1).count(),
        3,
        "one fragment per tile row, not one per row and column"
    );
    assert_eq!(one_line(&pulled, 1), along(&[(8.0, 12.0), (8.0, 28.0)]));
}

/// the geodukt driver widens a full-extent window past max_x and min_y to
/// take in the features on those edges, which must not double them
#[tokio::test]
async fn a_line_on_a_widened_window_edge_appears_once() {
    let east = seam_pull(Bbox::new(0.0, 8.0, 17.0, 32.0)).await;
    assert_eq!(
        east.features.iter().filter(|f| f.id == 2).count(),
        3,
        "the east edge line belongs to the tiles starting at x=16"
    );
    assert_eq!(one_line(&east, 2), along(&[(16.0, 12.0), (16.0, 28.0)]));

    let south = seam_pull(Bbox::new(0.0, 7.0, 17.0, 32.0)).await;
    assert_eq!(
        south.features.iter().filter(|f| f.id == 3).count(),
        2,
        "the south edge line belongs to the tile row ending at y=8"
    );
    assert_eq!(one_line(&south, 3), along(&[(2.0, 8.0), (14.0, 8.0)]));
}

/// same rule seen from the window: a line on the excluded edge belongs to
/// the neighbouring tile, exactly as a point there does
#[tokio::test]
async fn a_line_on_the_windows_excluded_edge_is_absent() {
    let clipped_at_the_seam = seam_pull(Bbox::new(0.0, 8.0, 8.0, 32.0)).await;
    assert!(
        !clipped_at_the_seam.features.iter().any(|f| f.id == 1),
        "the line on the window's max_x edge is the neighbour's"
    );
    let clipped_at_the_south = seam_pull(Bbox::new(0.0, 8.0, 17.0, 32.0)).await;
    assert!(
        !clipped_at_the_south.features.iter().any(|f| f.id == 3),
        "the line on the window's min_y edge is the neighbour's"
    );
}

#[tokio::test]
async fn dissolve_merges_the_fragments_of_each_feature() {
    let fragments = pull_window(8).await;
    let count = |id: u64| fragments.features.iter().filter(|f| f.id == id).count();
    assert!(count(0) > 1, "the zone polygon must arrive split");
    assert!(count(1) > 1, "the road must arrive split");
    assert!(count(2) > 1, "the scatter must arrive split");
    assert_eq!(count(3), 1, "the patch fits in one tile");

    let merged = fragments.dissolve();
    let ids: Vec<u64> = merged.features.iter().map(|f| f.id).collect();
    assert_eq!(ids, vec![0, 1, 2, 3], "one feature per id, ordered by id");
    assert_eq!(merged.bbox, fragments.bbox);
    assert_eq!(merged.resolution, fragments.resolution);

    let zone = &merged.features[0];
    assert_eq!(
        zone.properties.get("kind"),
        Some(&json!("zone")),
        "properties come from the first fragment"
    );
    let FeatureGeometry::Polygon(zone_poly) = &zone.geometry else {
        panic!(
            "the zone merges back to one polygon, got {:?}",
            zone.geometry
        );
    };
    // 24 x 24 outer minus the 4 x 4 hole
    assert!(
        (zone_poly.area() - 560.0).abs() < 1e-9,
        "merged area {}",
        zone_poly.area()
    );
    assert_eq!(
        zone_poly.interiors().len(),
        1,
        "the hole survives the seams it straddles"
    );
    assert!((zone_poly.interiors()[0].area() - 16.0).abs() < 1e-9);

    let FeatureGeometry::LineString(road) = &merged.features[1].geometry else {
        panic!("the road stitches back to one linestring");
    };
    assert_eq!(
        road.coords(),
        along(&[(2.0, 12.0), (14.0, 12.0)]),
        "stitching restores the source vertices"
    );

    let FeatureGeometry::MultiPoint(scatter) = &merged.features[2].geometry else {
        panic!("the scatter merges back to one multipoint");
    };
    let mut got: Vec<(u64, u64)> = scatter
        .points()
        .iter()
        .map(|p| (p.0.x.to_bits(), p.0.y.to_bits()))
        .collect();
    got.sort();
    let mut want: Vec<(u64, u64)> = [(1.5, 30.5), (9.5, 30.5), (17.5, 10.5)]
        .iter()
        .map(|(x, y)| (f64::to_bits(*x), f64::to_bits(*y)))
        .collect();
    want.sort();
    assert_eq!(got, want, "every member is kept exactly once");
}

/// what the stitch rests on off the integer grid: adjacent tiles cut a
/// crossing segment at the same coordinate, because Liang-Barsky solves the
/// same ratio from either side. re-clipping in assembly rebuilds a kept
/// endpoint as start plus (end - start), which is why the match is
/// ulp-scale rather than exact
#[test]
fn adjacent_tiles_cut_a_seam_crossing_at_the_same_point() {
    let line = FeatureGeometry::LineString(LineString::new(vec![
        Coord::new(0.3, 5.7),
        Coord::new(9.13, 11.27),
        Coord::new(15.77, 3.31),
    ]));
    let window = Bbox::new(0.0, 0.0, 16.0, 16.0);
    let tile = |min_x: f64| {
        let cut = geoplumb::chunk::clip_geometry(&line, &Bbox::new(min_x, 0.0, min_x + 8.0, 16.0));
        assert_eq!(cut.len(), 1, "one piece per tile");
        // assembly re-clips every fragment to the pulled window
        geoplumb::chunk::clip_geometry(&cut[0], &window)
            .pop()
            .expect("the piece is inside the window")
    };
    let (left, right) = (tile(0.0), tile(8.0));
    let (left_coords, right_coords) = (coords_of(&left), coords_of(&right));
    let close = |a: &Coord, b: &Coord| {
        (a.x - b.x).abs() <= 8.0 * f64::EPSILON * a.x.abs().max(1.0)
            && (a.y - b.y).abs() <= 8.0 * f64::EPSILON * a.y.abs().max(1.0)
    };
    let (seam_left, seam_right) = (left_coords.last().unwrap(), right_coords.first().unwrap());
    assert!(
        close(seam_left, seam_right),
        "the tiles cut the seam at {seam_left:?} and {seam_right:?}"
    );
    assert!(seam_left.x == 8.0 || seam_right.x == 8.0, "cut on the seam");

    let feature = |geometry| geoplumb::VectorFeature {
        id: 0,
        geometry,
        properties: HashMap::new(),
    };
    let merged = VectorChunk::new(
        vec![feature(right), feature(left)],
        window,
        1.0,
        Crs::wgs84(),
    )
    .dissolve();
    assert_eq!(merged.features.len(), 1, "the halves stitch back together");
    let mut want = left_coords.clone();
    want.extend_from_slice(&right_coords[1..]);
    assert_eq!(coords_of(&merged.features[0].geometry), want);
    assert!(close(want.first().unwrap(), &Coord::new(0.3, 5.7)));
    assert!(close(want.last().unwrap(), &Coord::new(15.77, 3.31)));
}

#[test]
fn dissolve_joins_line_pieces_that_run_opposite_ways() {
    let piece = |coords: &[(f64, f64)]| geoplumb::VectorFeature {
        id: 0,
        geometry: FeatureGeometry::LineString(LineString::new(
            coords.iter().map(|&(x, y)| Coord::new(x, y)).collect(),
        )),
        properties: HashMap::new(),
    };
    let window = Bbox::new(0.0, 0.0, 16.0, 16.0);
    for (pieces, want) in [
        (
            vec![
                piece(&[(2.0, 5.0), (8.0, 6.0)]),
                piece(&[(14.0, 3.0), (8.0, 6.0)]),
            ],
            [(2.0, 5.0), (8.0, 6.0), (14.0, 3.0)],
        ),
        (
            vec![
                piece(&[(8.0, 6.0), (2.0, 5.0)]),
                piece(&[(8.0, 6.0), (14.0, 3.0)]),
            ],
            [(14.0, 3.0), (8.0, 6.0), (2.0, 5.0)],
        ),
    ] {
        let merged = VectorChunk::new(pieces, window, 1.0, Crs::wgs84()).dissolve();
        assert_eq!(merged.features.len(), 1);
        let FeatureGeometry::LineString(line) = &merged.features[0].geometry else {
            panic!("the pieces stay apart: {:?}", merged.features[0].geometry);
        };
        let want: Vec<Coord> = want.iter().map(|&(x, y)| Coord::new(x, y)).collect();
        assert_eq!(line.coords(), want);
    }
}

#[tokio::test]
async fn dissolve_passes_an_unsplit_feature_through_untouched() {
    let merged = pull_window(8).await.dissolve();
    let patch = merged.features.iter().find(|f| f.id == 3).unwrap();
    let FeatureGeometry::Polygon(p) = &patch.geometry else {
        panic!("the patch stays a polygon");
    };
    assert_eq!(p.exterior().coords(), rect(17.0, 2.0, 22.0, 6.0).coords());
}

#[tokio::test]
async fn dissolve_of_an_untiled_pull_is_the_source_geometry() {
    // one tile over the whole window: nothing to merge, so this pins the
    // seam-split case above against the unsplit reference
    let whole = pull_window(64).await.dissolve();
    let tiled = pull_window(8).await.dissolve();
    let area = |c: &VectorChunk, id: u64| {
        polygon_area(&c.features.iter().find(|f| f.id == id).unwrap().geometry)
    };
    assert!((area(&whole, 0) - area(&tiled, 0)).abs() < 1e-9);
    assert!((area(&whole, 3) - area(&tiled, 3)).abs() < 1e-9);
}

/// apply an element to a whole-window chunk, the reference every chunked
/// pull is compared against
fn whole_window(element: &dyn Transform, chunk: &VectorChunk) -> VectorChunk {
    let req = WindowReq {
        bbox: chunk.bbox,
        resolution: chunk.resolution,
        time: None,
    };
    element
        .compute(&req, &Chunk::Vector(chunk.clone()))
        .unwrap()
        .into_vector()
        .unwrap()
}

async fn pull_through(element: Box<dyn Transform>) -> (VectorChunk, VectorChunk) {
    let mut g = Graph::new();
    let vec = g.add_source(Box::new(src()));
    let op = g.add_transform(vec, element);
    g.add_transform(op, Box::new(VecChunks(8)));
    let engine = Engine::new(g, 64 << 20).unwrap();
    let req = WindowReq {
        bbox: WINDOW,
        resolution: 1.0,
        time: None,
    };
    let chunked = engine.pull(op, req).await.unwrap().into_vector().unwrap();
    let source = engine.pull(vec, req).await.unwrap().into_vector().unwrap();
    (chunked, source)
}

#[tokio::test]
async fn filter_keeps_matching_features_chunk_by_chunk() {
    let filter = || VecFilter::new("kind = 'zone'").unwrap();
    let (chunked, source) = pull_through(Box::new(filter())).await;
    let ids: Vec<u64> = chunked.dissolve().features.iter().map(|f| f.id).collect();
    assert_eq!(ids, vec![0, 3], "only the zone-kind features survive");

    let reference = whole_window(&filter(), &source);
    assert_eq!(fingerprint(&chunked), fingerprint(&reference));
}

fn ogr_probe_rows() -> Vec<HashMap<String, serde_json::Value>> {
    vec![
        props(&[
            ("name", json!("France")),
            ("n", json!(10)),
            ("r", json!(1.5)),
            ("b", json!(true)),
        ]),
        props(&[
            ("name", json!("france")),
            ("n", json!(20)),
            ("r", json!(2.5)),
            ("b", json!(false)),
        ]),
        props(&[
            ("name", json!("Fr_nce")),
            ("n", json!(null)),
            ("r", json!(null)),
        ]),
        props(&[
            ("name", json!("O'Brien")),
            ("n", json!(30)),
            ("r", json!(-100.0)),
            ("b", json!(true)),
        ]),
    ]
}

fn kept_names(clause: &str) -> Vec<String> {
    let clause = WhereClause::parse(clause).unwrap_or_else(|e| panic!("{clause}: {e}"));
    ogr_probe_rows()
        .iter()
        .filter(|row| clause.matches(row).unwrap())
        .map(|row| row["name"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn where_clause_keeps_what_ogr2ogr_keeps() {
    // each expected list is what ogr2ogr -where kept from the same four rows in a geojson file, gdal 3.13.3
    let cases: &[(&str, &[&str])] = &[
        ("name = 'france'", &["France", "france"]),
        ("name <> 'france'", &["Fr_nce", "O'Brien"]),
        ("name != 'FRANCE'", &["Fr_nce", "O'Brien"]),
        ("NAME = 'france'", &["France", "france"]),
        ("\"name\" = 'France'", &["France", "france"]),
        ("name < 'f'", &[]),
        ("name < 'G'", &["France", "france", "Fr_nce"]),
        ("name >= 'france'", &["France", "france", "O'Brien"]),
        ("name BETWEEN 'A' AND 'G'", &["France", "france", "Fr_nce"]),
        ("name IN ('FRANCE')", &["France", "france"]),
        ("name LIKE 'fr%'", &["france"]),
        ("name LIKE 'FR%'", &[]),
        ("name LIKE 'Fr_nce'", &["France", "Fr_nce"]),
        ("name LIKE 'Fr\\_nce' ESCAPE '\\'", &["Fr_nce"]),
        ("name LIKE 'Fr%nce'", &["France", "Fr_nce"]),
        ("name LIKE '%'", &["France", "france", "Fr_nce", "O'Brien"]),
        ("name ILIKE 'fr%'", &["France", "france", "Fr_nce"]),
        ("name NOT LIKE 'fr%'", &["France", "Fr_nce", "O'Brien"]),
        ("name = 'O''Brien'", &["O'Brien"]),
        ("n > 15", &["france", "O'Brien"]),
        ("10 = n", &["France"]),
        ("n <> 10", &["france", "O'Brien"]),
        ("NOT n = 10", &["france", "O'Brien"]),
        ("NOT (n = 10)", &["france", "O'Brien"]),
        ("NOT n > 15", &["France"]),
        ("n IS NULL", &["Fr_nce"]),
        ("n IS NOT NULL", &["France", "france", "O'Brien"]),
        ("NOT n IS NULL", &["France", "france", "O'Brien"]),
        ("n = NULL", &[]),
        ("n BETWEEN 10 AND 20", &["France", "france"]),
        ("n NOT BETWEEN 10 AND 20", &["O'Brien"]),
        ("n BETWEEN 20 AND 10", &[]),
        ("n BETWEEN NULL AND 20", &[]),
        ("n NOT IN (10, 20)", &["O'Brien"]),
        ("n IN (10, NULL)", &["France"]),
        ("n IN (20, NULL)", &["france"]),
        ("n NOT IN (20, NULL)", &[]),
        ("n = 10 OR n = 20 AND name = 'x'", &["France"]),
        ("(n = 10 OR n = 20) AND name = 'x'", &[]),
        (
            "n = 10 AND NOT name = 'x' OR n = 30",
            &["France", "O'Brien"],
        ),
        (
            "NOT (n = 10 AND name = 'x')",
            &["France", "france", "Fr_nce", "O'Brien"],
        ),
        ("NOT (n = 10 OR name = 'x')", &["france", "O'Brien"]),
        ("n = 10 OR NOT n = 10", &["France", "france", "O'Brien"]),
        ("name LIKE 'fr%' OR n IS NULL", &["france", "Fr_nce"]),
        ("n IS NOT NULL AND NOT (n = 10 OR n = 20)", &["O'Brien"]),
        ("r < 0", &["O'Brien"]),
        ("r = -100", &["O'Brien"]),
        ("r > 1e0", &["France", "france"]),
        ("n = 1e1", &["France"]),
        ("n = 10.0", &["France"]),
        ("r IN (1.5)", &["France"]),
        ("b = 1", &["France", "O'Brien"]),
        ("n = r", &[]),
    ];
    for (clause, expected) in cases {
        assert_eq!(kept_names(clause), *expected, "{clause}");
    }
}

#[test]
fn where_clause_refuses_what_it_cannot_evaluate() {
    for clause in [
        "n + 1 = 11",
        "b = TRUE",
        "n = 10 garbage",
        "upper(name) = 'X'",
        "n IN (SELECT 1)",
    ] {
        assert!(WhereClause::parse(clause).is_err(), "{clause} parsed");
    }
    let row = props(&[("name", json!("France")), ("tags", json!(["a"]))]);
    for clause in ["name > 10", "name = 10", "tags = 'a'"] {
        let parsed = WhereClause::parse(clause).unwrap();
        assert!(parsed.matches(&row).is_err(), "{clause} evaluated");
    }
}

fn schema() -> VecSchema {
    VecSchema {
        rename: HashMap::from([("kind".to_string(), "class".to_string())]),
        drop: vec!["v".to_string()],
        add: HashMap::from([("src".to_string(), json!("vec"))]),
        ..VecSchema::default()
    }
}

#[test]
fn schema_select_keeps_the_named_fields_ignoring_case() {
    let schema = VecSchema {
        select: Some(vec!["KIND".to_string(), "absent".to_string()]),
        ..VecSchema::default()
    };
    let chunk = VectorChunk::new(
        vec![geoplumb::VectorFeature {
            id: 0,
            geometry: FeatureGeometry::Point(Point::new(1.0, 1.0)),
            properties: props(&[("kind", json!("zone")), ("v", json!(3))]),
        }],
        WINDOW,
        1.0,
        Crs::wgs84(),
    );
    let selected = whole_window(&schema, &chunk);
    assert_eq!(
        selected.features[0].properties,
        props(&[("kind", json!("zone"))])
    );
}

#[tokio::test]
async fn schema_renames_drops_and_adds_chunk_by_chunk() {
    let (chunked, source) = pull_through(Box::new(schema())).await;
    let merged = chunked.dissolve();
    let zone = merged.features.iter().find(|f| f.id == 0).unwrap();
    assert_eq!(zone.properties.get("class"), Some(&json!("zone")));
    assert!(!zone.properties.contains_key("kind"), "renamed away");
    assert!(!zone.properties.contains_key("v"), "dropped");
    assert_eq!(zone.properties.get("src"), Some(&json!("vec")));

    let reference = whole_window(&schema(), &source);
    assert_eq!(fingerprint(&chunked), fingerprint(&reference));
    assert!(
        (polygon_area(&zone.geometry) - 560.0).abs() < 1e-9,
        "geometry is untouched"
    );
}

fn expression() -> VecExpression {
    VecExpression::new(vec![
        ("half".to_string(), Expression::parse("v / 2")),
        ("copy".to_string(), Expression::parse("$prop.kind")),
        ("tag".to_string(), Expression::parse("vec")),
    ])
    .unwrap()
}

#[tokio::test]
async fn expression_adds_columns_chunk_by_chunk() {
    let (chunked, source) = pull_through(Box::new(expression())).await;
    let merged = chunked.dissolve();
    let road = merged.features.iter().find(|f| f.id == 1).unwrap();
    assert_eq!(road.properties.get("half"), Some(&json!(4.5)));
    assert_eq!(road.properties.get("copy"), Some(&json!("road")));
    assert_eq!(road.properties.get("tag"), Some(&json!("vec")));
    assert_eq!(road.properties.get("v"), Some(&json!(9)), "kept");

    let reference = whole_window(&expression(), &source);
    assert_eq!(fingerprint(&chunked), fingerprint(&reference));
}

#[test]
fn expression_refuses_geometry_measures_on_fragments() {
    for text in [
        "$area",
        "$length",
        "$num_vertices",
        "$geom_type",
        "$area / 4047",
    ] {
        let error = VecExpression::new(vec![("m".to_string(), Expression::parse(text))])
            .err()
            .unwrap_or_else(|| panic!("{text} ran per fragment"));
        assert!(error.to_string().contains("column 'm'"), "{error}");
    }
}

#[test]
fn expression_evaluates_each_form_on_a_whole_feature() {
    let square = FeatureGeometry::Polygon(Polygon::new(rect(0.0, 0.0, 2.0, 3.0), vec![]));
    let properties = props(&[("population", json!(1000)), ("name", json!("x"))]);
    let value = |text: &str| {
        Expression::parse(text)
            .evaluate(&square, &properties)
            .unwrap()
    };
    assert_eq!(value("$area"), json!(6.0));
    assert_eq!(value("$length"), json!(0.0), "a polygon has no line length");
    assert_eq!(value("$num_vertices"), json!(11));
    assert_eq!(value("$geom_type"), json!("Polygon"));
    assert_eq!(value("$prop.name"), json!("x"));
    assert_eq!(value("$prop.missing"), serde_json::Value::Null);
    assert_eq!(value("population / 1000"), json!(1.0));
    assert_eq!(value("$area / 2"), json!(3.0));
    assert_eq!(value("$num_vertices + 1"), json!(12.0));
    assert_eq!(value("$geom_type * 2"), serde_json::Value::Null);
    assert_eq!(value("population / 0"), json!(0.0));
    assert_eq!(value("name * 2"), serde_json::Value::Null, "not a number");
    assert_eq!(value(" just text "), json!("just text"));
    assert!(
        Expression::parse("population * inf")
            .evaluate(&square, &properties)
            .is_err(),
        "infinity has no json number"
    );
}

fn boundary() -> MultiPolygon {
    MultiPolygon::new(vec![Polygon::new(rect(4.0, 12.0, 20.0, 28.0), vec![])])
}

#[tokio::test]
async fn clip_cuts_fragments_to_the_boundary_chunk_by_chunk() {
    let (chunked, source) = pull_through(Box::new(VecClip {
        boundary: boundary(),
    }))
    .await;
    let chunked_area: f64 = chunked
        .features
        .iter()
        .filter(|f| f.id == 0)
        .map(|f| polygon_area(&f.geometry))
        .sum();
    // the 16 x 16 boundary minus the 4 x 4 hole it fully contains
    assert!(
        (chunked_area - 240.0).abs() < 1e-6,
        "clipped area {chunked_area}"
    );

    let reference = whole_window(
        &VecClip {
            boundary: boundary(),
        },
        &source,
    );
    let whole_area: f64 = reference
        .features
        .iter()
        .filter(|f| f.id == 0)
        .map(|f| polygon_area(&f.geometry))
        .sum();
    assert!(
        (chunked_area - whole_area).abs() < 1e-6,
        "chunked {chunked_area} vs whole {whole_area}"
    );
    assert!(
        !chunked.features.iter().any(|f| f.id == 3),
        "the patch lies outside the boundary and is dropped"
    );
}

#[test]
fn clip_cuts_lines_and_drops_outside_points() {
    let features = vec![
        geoplumb::VectorFeature {
            id: 0,
            geometry: FeatureGeometry::LineString(LineString::new(along(&[
                (0.0, 20.0),
                (24.0, 20.0),
            ]))),
            properties: HashMap::new(),
        },
        geoplumb::VectorFeature {
            id: 1,
            geometry: FeatureGeometry::Point(Point::new(10.0, 20.0)),
            properties: HashMap::new(),
        },
        geoplumb::VectorFeature {
            id: 2,
            geometry: FeatureGeometry::Point(Point::new(1.0, 20.0)),
            properties: HashMap::new(),
        },
    ];
    let clipped = whole_window(
        &VecClip {
            boundary: boundary(),
        },
        &VectorChunk::new(features, WINDOW, 1.0, Crs::wgs84()),
    );
    assert_eq!(
        clipped.features.iter().map(|f| f.id).collect::<Vec<_>>(),
        vec![0, 1],
        "the point outside the boundary is dropped"
    );
    let FeatureGeometry::LineString(line) = &clipped.features[0].geometry else {
        panic!("the line stays one piece");
    };
    assert_eq!(line.coords().first(), Some(&Coord::new(4.0, 20.0)));
    assert_eq!(line.coords().last(), Some(&Coord::new(20.0, 20.0)));
    assert!(
        line.coords()
            .iter()
            .all(|c| c.x >= 4.0 && c.x <= 20.0 && c.y == 20.0),
        "nothing outside the boundary survives"
    );
}

/// vector identity that insists on web mercator, the demand that makes the
/// solver splice a vector reproject
struct MercatorVec;

impl Transform for MercatorVec {
    fn identity(&self) -> String {
        "MercatorVec".into()
    }

    fn constraint(&self) -> Constraint {
        Constraint::Identity(CapsSet::one(CapsPattern::Vector(VectorPattern {
            crs: SetField::one(Crs::web_mercator()),
            ..VectorPattern::default()
        })))
    }

    fn plan(&self, out: &WindowReq) -> geoplumb::Result<WindowReq> {
        Ok(*out)
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> geoplumb::Result<Chunk> {
        Ok(Chunk::Vector(input.vector()?.crop_to(&out.bbox)))
    }
}

/// a square in wgs84 with quarter-degree vertex spacing, so the source's
/// base resolution is a binary-exact 0.25
fn lonlat_src() -> VecSrc {
    let ring = Ring::new(vec![
        Coord::new(7.0, 46.5),
        Coord::new(7.25, 46.5),
        Coord::new(7.5, 46.5),
        Coord::new(7.5, 46.75),
        Coord::new(7.5, 47.0),
        Coord::new(7.25, 47.0),
        Coord::new(7.0, 47.0),
        Coord::new(7.0, 46.75),
        Coord::new(7.0, 46.5),
    ]);
    VecSrc::new(
        FeatureCollection {
            features: vec![feature(
                FeatureGeometry::Polygon(Polygon::new(ring, vec![])),
                props(&[("kind", json!("zone"))]),
            )],
        },
        Crs::wgs84(),
    )
    .unwrap()
}

#[tokio::test]
async fn a_vector_crs_demand_autoplugs_a_reproject() {
    let mut g = Graph::new();
    let vec = g.add_source(Box::new(lonlat_src()));
    let merc = g.add_transform(vec, Box::new(MercatorVec));
    let burn = g.add_transform(
        merc,
        Box::new(geoplumb::elements::Rasterize {
            burn: geoplumb::elements::Burn::Constant(1.0),
        }),
    );
    let engine = Engine::new(g, 64 << 20).unwrap();
    assert!(matches!(engine.caps(vec), Caps::Vector(_)));
    assert_eq!(
        engine.caps(vec).vector().crs,
        Crs::wgs84(),
        "the source keeps its own crs"
    );
    assert_eq!(engine.caps(merc).vector().crs, Crs::web_mercator());
    assert_eq!(
        engine.caps(burn).raster().crs,
        Crs::web_mercator(),
        "the burn takes the reprojected crs"
    );

    let fwd = projicio_core::Transform::new("EPSG:4326", "EPSG:3857").unwrap();
    let Coord3d { x: x0, y: y1, .. } = fwd.convert(Coord3d::new(7.0, 47.0, 0.0)).unwrap();
    let Coord3d { x: x1, y: y0, .. } = fwd.convert(Coord3d::new(7.5, 46.5, 0.0)).unwrap();
    let res = engine.grid(merc).base_resolution;
    let pulled = engine
        .pull(
            merc,
            WindowReq {
                bbox: Bbox::new(x0 - res, y0 - res, x1 + res, y1 + res),
                resolution: res,
                time: None,
            },
        )
        .await
        .unwrap()
        .into_vector()
        .unwrap();
    assert_eq!(pulled.crs, Crs::web_mercator());
    let fragments: Vec<Coord> = pulled
        .features
        .iter()
        .flat_map(|f| coords_of(&f.geometry))
        .collect();
    assert!(
        fragments
            .iter()
            .all(|c| c.x >= x0 - 1.0 && c.x <= x1 + 1.0 && c.y >= y0 - 1.0 && c.y <= y1 + 1.0),
        "the projected square lands inside its mercator envelope"
    );
    for (edge, want) in [("west", x0), ("east", x1)] {
        assert!(
            fragments.iter().any(|c| (c.x - want).abs() < 1e-9),
            "the {edge} edge is where projicio puts it"
        );
    }

    let merged = pulled.dissolve();
    assert_eq!(merged.features.len(), 1);
    // lon and lat map to x and y independently, so the square stays a
    // rectangle and its area is the projected side lengths. the union
    // behind dissolve snaps vertices, hence a relative tolerance
    let area = polygon_area(&merged.features[0].geometry);
    let want = (x1 - x0) * (y1 - y0);
    assert!((area / want - 1.0).abs() < 1e-7, "merged area {area}");
}

#[test]
fn reproject_matches_projicio_vertex_by_vertex_on_features() {
    let source = Polygon::new(
        Ring::new(vec![
            Coord::new(7.0, 46.5),
            Coord::new(7.5, 46.5),
            Coord::new(7.5, 47.0),
            Coord::new(7.0, 47.0),
            Coord::new(7.0, 46.5),
        ]),
        vec![],
    );
    let mut element = Reproject::new(Crs::web_mercator());
    let caps = |crs| {
        Caps::Vector(VectorCaps {
            crs,
            resolution: geoplumb::caps::ResRange::ANY,
            chunk_px: 256,
        })
    };
    element
        .configure(
            &caps(Crs::wgs84()),
            InputArea {
                grid: geoplumb::window::GridSpec {
                    origin_x: 0.0,
                    origin_y: 0.0,
                    base_resolution: 1.0,
                    chunk_px: 256,
                    chunk_px_halving_levels: 0,
                },
                extent: None,
                data_bounds: None,
            },
            &caps(Crs::web_mercator()),
        )
        .unwrap();

    let fwd = projicio_core::Transform::new("EPSG:4326", "EPSG:3857").unwrap();
    let Coord3d { x: x0, y: y0, .. } = fwd.convert(Coord3d::new(7.0, 46.5, 0.0)).unwrap();
    let Coord3d { x: x1, y: y1, .. } = fwd.convert(Coord3d::new(7.5, 47.0, 0.0)).unwrap();
    let out = WindowReq {
        bbox: Bbox::new(x0 - 1000.0, y0 - 1000.0, x1 + 1000.0, y1 + 1000.0),
        resolution: 100.0,
        time: None,
    };
    let input = Chunk::Vector(VectorChunk::new(
        vec![geoplumb::VectorFeature {
            id: 7,
            geometry: FeatureGeometry::Polygon(source.clone()),
            properties: props(&[("kind", json!("zone"))]),
        }],
        Bbox::new(7.0, 46.5, 7.5, 47.0),
        0.25,
        Crs::wgs84(),
    ));
    let got = element
        .compute(&out, &input)
        .unwrap()
        .into_vector()
        .unwrap();
    assert_eq!(got.crs, Crs::web_mercator());
    assert_eq!(got.features.len(), 1);
    assert_eq!(got.features[0].id, 7, "ids and properties ride along");
    assert_eq!(got.features[0].properties.get("kind"), Some(&json!("zone")));

    let want: Vec<Coord> = source
        .exterior()
        .coords()
        .iter()
        .map(|c| {
            let projected = fwd.convert(Coord3d::new(c.x, c.y, 0.0)).unwrap();
            Coord::new(projected.x, projected.y)
        })
        .collect();
    let FeatureGeometry::Polygon(p) = &got.features[0].geometry else {
        panic!("a polygon in, a polygon out");
    };
    assert_eq!(p.exterior().coords(), want.as_slice());
}

fn coord_bounds(coords: &[Coord]) -> [f64; 4] {
    coords.iter().fold(
        [
            f64::INFINITY,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NEG_INFINITY,
        ],
        |b, c| [b[0].min(c.x), b[1].min(c.y), b[2].max(c.x), b[3].max(c.y)],
    )
}

const LONLAT_CELL: f64 = 0.005;
const LONLAT_VALUE: f64 = 5.0;

fn lonlat_raster() -> RasterSrc {
    let side = (0.5 / LONLAT_CELL).round() as usize;
    let band = Raster::from_vec(
        side,
        side,
        vec![LONLAT_VALUE; side * side],
        LONLAT_CELL,
        f64::NAN,
    )
    .unwrap();
    RasterSrc::new(
        BandedRaster::new(vec![band]).unwrap(),
        7.0,
        47.0,
        Crs::wgs84(),
        ValueKind::Continuous,
    )
}

#[tokio::test]
async fn one_reproject_element_takes_a_raster_and_a_vector_chain() {
    let mut g = Graph::new();
    let features = g.add_source(Box::new(lonlat_src()));
    let features_tip = g.add_transform(features, Box::new(Reproject::new(Crs::web_mercator())));
    let raster = g.add_source(Box::new(lonlat_raster()));
    let raster_tip = g.add_transform(raster, Box::new(Reproject::new(Crs::web_mercator())));
    let engine = Engine::new(g, 64 << 20).unwrap();
    assert_eq!(engine.caps(features_tip).vector().crs, Crs::web_mercator());
    assert_eq!(engine.caps(raster_tip).raster().crs, Crs::web_mercator());

    let fwd = projicio_core::Transform::new("EPSG:4326", "EPSG:3857").unwrap();
    let Coord3d { x: x0, y: y1, .. } = fwd.convert(Coord3d::new(7.0, 47.0, 0.0)).unwrap();
    let Coord3d { x: x1, y: y0, .. } = fwd.convert(Coord3d::new(7.5, 46.5, 0.0)).unwrap();
    let window = WindowReq {
        bbox: Bbox::new(x0 - 2000.0, y0 - 2000.0, x1 + 2000.0, y1 + 2000.0),
        resolution: 500.0,
        time: None,
    };

    let pulled = engine
        .pull(features_tip, window)
        .await
        .unwrap()
        .into_vector()
        .unwrap();
    assert_eq!(pulled.crs, Crs::web_mercator());
    let merged = pulled.dissolve();
    assert_eq!(merged.features.len(), 1);
    let [min_x, min_y, max_x, max_y] = coord_bounds(&coords_of(&merged.features[0].geometry));
    for (got, want) in [(min_x, x0), (min_y, y0), (max_x, x1), (max_y, y1)] {
        assert!((got - want).abs() < 1.0, "{got} against {want}");
    }

    let pulled = engine
        .pull(raster_tip, window)
        .await
        .unwrap()
        .into_raster()
        .unwrap();
    assert_eq!(pulled.crs, Crs::web_mercator());
    let values: Vec<f64> = pulled
        .bands
        .band(0)
        .unwrap()
        .to_raster()
        .unwrap()
        .data()
        .to_vec();
    let finite: Vec<f64> = values.into_iter().filter(|v| v.is_finite()).collect();
    assert!(finite.len() > 100, "only {} pixels warped", finite.len());
    assert!(finite.iter().all(|v| (v - LONLAT_VALUE).abs() < 1e-9));
}

#[tokio::test]
async fn a_polygon_reaching_the_pole_reprojects_to_the_edge_of_web_mercator() {
    let half_world = 20_037_508.342_789_244;
    polygon_reaching_the_pole_reprojects_to_the_edge_of_web_mercator(Crs::wgs84(), -half_world)
        .await;
    // epsg 4322 is wgs 72 lon/lat, whose helmert operations to wgs 84 cover the world
    // echo -85.05112877980659 -10 | cs2cs -d 6 EPSG:4322 EPSG:3857
    let wgs72_south_edge = -20_037_504.258_196;
    polygon_reaching_the_pole_reprojects_to_the_edge_of_web_mercator(
        Crs::from_epsg(4322).unwrap(),
        wgs72_south_edge,
    )
    .await;
}

async fn polygon_reaching_the_pole_reprojects_to_the_edge_of_web_mercator(
    crs: Crs,
    south_edge: f64,
) {
    let half_world = 20_037_508.342_789_244;
    let source = VecSrc::new(
        FeatureCollection {
            features: vec![feature(
                FeatureGeometry::Polygon(Polygon::new(rect(-10.0, -90.0, 10.0, -60.0), vec![])),
                props(&[("kind", json!("cap"))]),
            )],
        },
        crs.clone(),
    )
    .unwrap();
    let mut g = Graph::new();
    let src = g.add_source(Box::new(source));
    let tip = g.add_transform(src, Box::new(Reproject::new(Crs::web_mercator())));
    let engine = Engine::new(g, 64 << 20).unwrap();

    let fwd = projicio_core::Transform::new(&crs.transform_input(), "EPSG:3857").unwrap();
    let Coord3d {
        x: x0, y: north, ..
    } = fwd.convert(Coord3d::new(-10.0, -60.0, 0.0)).unwrap();
    let Coord3d { x: x1, .. } = fwd.convert(Coord3d::new(10.0, -60.0, 0.0)).unwrap();
    // a window reaching far below the mercator square plans a lon/lat read
    // past the pole, which hands the reproject vertices at -90
    let window = WindowReq {
        bbox: Bbox::new(
            x0 - 50_000.0,
            -3.0 * half_world,
            x1 + 50_000.0,
            north + 50_000.0,
        ),
        resolution: 20_000.0,
        time: None,
    };
    let pulled = engine
        .pull(tip, window)
        .await
        .unwrap()
        .into_vector()
        .unwrap();
    let merged = pulled.dissolve();
    assert_eq!(merged.features.len(), 1);
    let [min_x, min_y, max_x, max_y] = coord_bounds(&coords_of(&merged.features[0].geometry));
    assert!(
        (min_y - south_edge).abs() < 1.0,
        "{crs} south edge at {min_y}"
    );
    assert!((max_y - north).abs() < 1.0, "{crs} north edge at {max_y}");
    assert!((min_x - x0).abs() < 1.0 && (max_x - x1).abs() < 1.0);
}

#[tokio::test]
async fn a_polygon_outside_every_operation_area_projects_through_the_ballpark_operation() {
    // epsg 4269 is nad83 lon/lat, and only its ballpark operation to wgs 84 reaches antarctica
    let source = VecSrc::new(
        FeatureCollection {
            features: vec![feature(
                FeatureGeometry::Polygon(Polygon::new(rect(-10.0, -80.0, 10.0, -60.0), vec![])),
                props(&[("kind", json!("antarctic"))]),
            )],
        },
        Crs::from_epsg(4269).unwrap(),
    )
    .unwrap();
    let mut g = Graph::new();
    let src = g.add_source(Box::new(source));
    let tip = g.add_transform(src, Box::new(Reproject::new(Crs::web_mercator())));
    let engine = Engine::new(g, 64 << 20).unwrap();
    let window = WindowReq {
        bbox: Bbox::new(-1_500_000.0, -16_000_000.0, 1_500_000.0, -8_000_000.0),
        resolution: 20_000.0,
        time: None,
    };
    let pulled = engine
        .pull(tip, window)
        .await
        .unwrap()
        .into_vector()
        .unwrap();
    let merged = pulled.dissolve();
    assert_eq!(merged.features.len(), 1);
    let [min_x, min_y, max_x, max_y] = coord_bounds(&coords_of(&merged.features[0].geometry));
    // printf -- '-60 -10\n-80 10\n' | cs2cs -d 6 EPSG:4269 EPSG:3857
    assert!(
        (min_x + 1_113_194.907_933).abs() < 1.0,
        "west edge at {min_x}"
    );
    assert!(
        (max_y + 8_399_737.889_818).abs() < 1.0,
        "north edge at {max_y}"
    );
    assert!(
        (max_x - 1_113_194.907_933).abs() < 1.0,
        "east edge at {max_x}"
    );
    assert!(
        (min_y + 15_538_711.096_309).abs() < 1.0,
        "south edge at {min_y}"
    );
}

fn closed_ring(coords: &[(f64, f64)]) -> Ring {
    let closing = coords.iter().chain(coords.first());
    Ring::new(closing.map(|&(x, y)| Coord::new(x, y)).collect())
}

#[test]
fn a_window_across_the_arms_of_a_u_leaves_two_polygons() {
    let u = FeatureGeometry::Polygon(Polygon::new(
        closed_ring(&[
            (0.0, 0.0),
            (10.0, 0.0),
            (10.0, 10.0),
            (7.0, 10.0),
            (7.0, 3.0),
            (3.0, 3.0),
            (3.0, 10.0),
            (0.0, 10.0),
        ]),
        vec![],
    ));
    let cut = geoplumb::chunk::clip_geometry(&u, &Bbox::new(-5.0, 5.0, 15.0, 9.0));
    let [FeatureGeometry::MultiPolygon(arms)] = cut.as_slice() else {
        panic!("{cut:?}");
    };
    let areas: Vec<f64> = arms.polygons().iter().map(Polygon::area).collect();
    assert_eq!(areas, [12.0, 12.0]);
}

#[test]
fn a_cut_polygon_keeps_a_vertex_on_a_straight_border() {
    // vertices on a parallel are bends once projected
    let on_the_parallel = Coord::new(4.0, 0.0);
    let country = FeatureGeometry::Polygon(Polygon::new(
        closed_ring(&[
            (0.0, 0.0),
            (4.0, 0.0),
            (10.0, 0.0),
            (10.0, 10.0),
            (0.0, 10.0),
        ]),
        vec![],
    ));
    let cut = geoplumb::chunk::clip_geometry(&country, &Bbox::new(-5.0, -5.0, 8.0, 15.0));
    let [FeatureGeometry::Polygon(piece)] = cut.as_slice() else {
        panic!("{cut:?}");
    };
    assert!(piece.exterior().coords().contains(&on_the_parallel));
}

#[test]
fn a_hole_the_window_cuts_becomes_part_of_the_outline() {
    let holed = FeatureGeometry::Polygon(Polygon::new(
        closed_ring(&[(0.0, 0.0), (10.0, 0.0), (10.0, 10.0), (0.0, 10.0)]),
        vec![closed_ring(&[
            (3.0, 3.0),
            (3.0, 8.0),
            (7.0, 8.0),
            (7.0, 3.0),
        ])],
    ));
    let cut = geoplumb::chunk::clip_geometry(&holed, &Bbox::new(-5.0, 5.0, 15.0, 15.0));
    let [FeatureGeometry::Polygon(outline)] = cut.as_slice() else {
        panic!("{cut:?}");
    };
    assert!(outline.interiors().is_empty());
    assert_eq!(outline.area(), 38.0);
}

#[test]
fn a_polygon_with_no_area_goes_whole_to_the_tile_holding_its_first_vertex() {
    // dwd's Pollenfluggebiete.23, which ogr reads as this polygon
    let flat = FeatureGeometry::Polygon(Polygon::new(
        Ring::new(vec![
            Coord::new(9.0223, 53.8794),
            Coord::new(9.0223, 53.8794),
            Coord::new(9.0226, 53.8794),
            Coord::new(9.0223, 53.8794),
        ]),
        vec![],
    ));
    let left = geoplumb::chunk::clip_geometry(&flat, &Bbox::new(9.0, 53.8, 9.0225, 53.9));
    let right = geoplumb::chunk::clip_geometry(&flat, &Bbox::new(9.0225, 53.8, 9.1, 53.9));
    assert_eq!(left, vec![flat]);
    assert!(right.is_empty());
}

#[test]
fn a_whole_geometry_is_projected_past_the_web_mercator_latitudes() {
    let transform = projicio_core::Transform::new("EPSG:4326", "EPSG:3857").unwrap();
    let ends = [(10.0, 89.0), (10.0, -89.0)];
    let line = LineString::new(ends.map(|(x, y)| Coord::new(x, y)).to_vec());
    let projected = project_geometry(&FeatureGeometry::LineString(line), &transform).unwrap();
    let FeatureGeometry::LineString(projected) = projected else {
        panic!("a line became {projected:?}");
    };
    // the spherical mercator northing, radius * ln(tan(45 degrees + latitude / 2))
    let northing = |latitude: f64| {
        6_378_137.0
            * (std::f64::consts::FRAC_PI_4 + latitude.to_radians() / 2.0)
                .tan()
                .ln()
    };
    assert_eq!(projected.coords().len(), ends.len());
    for (coord, (_, latitude)) in projected.coords().iter().zip(ends) {
        assert!(
            (coord.x - 6_378_137.0 * 10f64.to_radians()).abs() < 1e-6,
            "{coord:?}"
        );
        assert!((coord.y - northing(latitude)).abs() < 1e-3, "{coord:?}");
    }
}

#[test]
fn a_point_the_target_crs_cannot_represent_fails_the_whole_geometry() {
    let transform = projicio_core::Transform::new("EPSG:4326", "EPSG:3857").unwrap();
    let points = MultiPoint::new(vec![Point::new(0.0, 0.0), Point::new(0.0, 91.0)]);
    let error = project_geometry(&FeatureGeometry::MultiPoint(points), &transform)
        .unwrap_err()
        .to_string();
    assert!(error.contains("the point (0, 91)"), "{error}");
}
