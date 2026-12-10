use std::path::{Path, PathBuf};

use geoplumb::element::Source;
use geoplumb::elements::{VectorTileFormat, VectorTileSrc, vector_tile_layers};
use geoplumb::{Engine, Graph, VectorChunk, WindowReq};
use serde_json::Value;
use topoi_core::Coord;
use topoi_core::geojson::FeatureGeometry;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/vector_tile_fixture")
        .join(name)
}

fn tilesets() -> [(PathBuf, VectorTileFormat); 3] {
    [
        (fixture("mvt/1"), VectorTileFormat::Mvt),
        (fixture("fixture.mbtiles"), VectorTileFormat::Mbtiles),
        (fixture("fixture.pmtiles"), VectorTileFormat::Pmtiles),
    ]
}

fn pull_whole(source: VectorTileSrc) -> VectorChunk {
    let request = WindowReq {
        bbox: source.extent().unwrap(),
        resolution: source.grid().base_resolution,
        time: None,
    };
    let mut graph = Graph::new();
    let node = graph.add_source(Box::new(source));
    let engine = Engine::new(graph, 64 << 20).unwrap();
    tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(engine.pull(node, request))
        .unwrap()
        .into_vector()
        .unwrap()
        .dissolve()
}

fn exterior(geometry: &FeatureGeometry) -> Vec<Coord> {
    let FeatureGeometry::MultiPolygon(polygons) = geometry else {
        panic!("tilestats types the areas layer as multipolygons, got {geometry:?}");
    };
    polygons.polygons()[0].exterior().coords().to_vec()
}

#[test]
fn info_matches_ogrinfo() {
    for (path, format) in tilesets() {
        let layers = vector_tile_layers(&path, format).unwrap();
        let summary: Vec<(&str, &str, u64)> = layers
            .iter()
            .map(|layer| (layer.name.as_str(), layer.ogr_geometry_type, layer.features))
            .collect();
        // ogrinfo -so -al on each fixture
        assert_eq!(
            summary,
            [
                ("areas", "MultiPolygon", 5),
                ("places", "MultiPoint", 2),
                ("roads", "MultiLineString", 2)
            ],
            "{path:?}"
        );
        let places: Vec<(&str, &str)> = layers[1]
            .ogr_field_types
            .iter()
            .map(|(name, kind)| (name.as_str(), *kind))
            .collect();
        assert_eq!(
            places,
            [
                ("mvt_id", "Integer64"),
                ("name", "String"),
                ("population", "Integer64"),
                ("ratio", "Real"),
                ("capital", "Integer(Boolean)")
            ]
        );
        let extent = layers[0].extent.unwrap();
        assert!(
            (extent.min_x - -11131949.079327356).abs() < 1e-6,
            "{extent:?}"
        );
        assert!(
            (extent.max_y - 11068715.659379492).abs() < 1e-6,
            "{extent:?}"
        );
    }
}

#[test]
fn reads_each_tile_piece_clipped_and_numbered_as_ogr() {
    for (path, format) in tilesets() {
        let source = VectorTileSrc::open(&path, format, Some("areas")).unwrap();
        let chunk = pull_whole(source);
        let ids: Vec<u64> = chunk.features.iter().map(|feature| feature.id).collect();
        // ogr numbers a feature (index in tile << 2z) plus the tile, x-major in a directory and y-major otherwise
        let expected = match format {
            VectorTileFormat::Mvt => [0, 1, 2, 3, 6],
            VectorTileFormat::Mbtiles | VectorTileFormat::Pmtiles => [0, 1, 2, 3, 5],
        };
        assert_eq!(ids, expected, "{path:?}");
        let cross: Vec<_> = chunk
            .features
            .iter()
            .filter(|feature| feature.properties["name"] == "cross")
            .collect();
        assert_eq!(
            cross.len(),
            4,
            "the meridian and equator cut the cross into four tile pieces"
        );
        assert!(cross.iter().all(|feature| feature.properties["rank"] == 1));
        assert!(
            cross
                .iter()
                .all(|feature| feature.properties["mvt_id"] == Value::Null)
        );
        // gdal's MVT driver clips at the tile edge, which passes through 0, 0
        for piece in &cross {
            let ring = exterior(&piece.geometry);
            assert!(ring.iter().any(|c| c.x == 0.0 && c.y == 0.0), "{ring:?}");
            let far = ring.iter().map(|c| c.x.abs()).fold(0.0, f64::max);
            assert!((far - 2225846.26366433).abs() < 1e-6, "{ring:?}");
        }
        let frame = chunk
            .features
            .iter()
            .find(|feature| feature.properties["name"] == "frame")
            .unwrap();
        let FeatureGeometry::MultiPolygon(polygons) = &frame.geometry else {
            panic!("frame reads as a multipolygon");
        };
        assert_eq!(polygons.polygons()[0].interiors().len(), 1);
    }
}

#[test]
fn reads_typed_attributes_and_points() {
    let source = VectorTileSrc::open(
        &fixture("fixture.pmtiles"),
        VectorTileFormat::Pmtiles,
        Some("places"),
    )
    .unwrap();
    let chunk = pull_whole(source);
    let west = &chunk.features[0];
    assert_eq!(west.properties["population"], Value::from(5_000_000_000i64));
    assert_eq!(west.properties["ratio"], Value::from(0.25));
    assert_eq!(west.properties["capital"], Value::Bool(true));
    let FeatureGeometry::MultiPoint(points) = &west.geometry else {
        panic!("tilestats types the places layer as multipoints");
    };
    let point = points.points()[0].0;
    assert!((point.x - -11134123.2881319).abs() < 1e-6);
    assert!((point.y - 3502650.38413992).abs() < 1e-6);
}

#[test]
fn a_directory_without_metadata_scans_its_tiles_for_the_schema() {
    let copy = tempfile::tempdir().unwrap();
    for entry in ["0/0", "1/0", "1/1"] {
        std::fs::create_dir_all(copy.path().join(entry)).unwrap();
    }
    for tile in [
        "0/0/0.pbf",
        "1/0/0.pbf",
        "1/0/1.pbf",
        "1/1/0.pbf",
        "1/1/1.pbf",
    ] {
        std::fs::copy(fixture("mvt").join(tile), copy.path().join(tile)).unwrap();
    }
    let layers = vector_tile_layers(&copy.path().join("1"), VectorTileFormat::Mvt).unwrap();
    let places = layers.iter().find(|layer| layer.name == "places").unwrap();
    // without tilestats each tile's places layer holds single points, which the directory layer names as multipoints
    assert_eq!(places.ogr_geometry_type, "MultiPoint");
    let kinds: Vec<(&str, &str)> = places
        .ogr_field_types
        .iter()
        .map(|(name, kind)| (name.as_str(), *kind))
        .collect();
    // gdal's MVT writer stores 0.25 and -1.5 as float values, which ogrinfo types Real(Float32) without metadata
    assert_eq!(
        kinds,
        [
            ("mvt_id", "Integer64"),
            ("name", "String"),
            ("population", "Integer64"),
            ("ratio", "Real(Float32)"),
            ("capital", "Integer(Boolean)")
        ]
    );
    let source = VectorTileSrc::open(
        &copy.path().join("1"),
        VectorTileFormat::Mvt,
        Some("places"),
    )
    .unwrap();
    let chunk = pull_whole(source);
    assert!(matches!(
        chunk.features[0].geometry,
        FeatureGeometry::Point(_)
    ));
}

#[test]
fn a_tileset_of_several_layers_needs_one_named() {
    let error = VectorTileSrc::open(&fixture("fixture.mbtiles"), VectorTileFormat::Mbtiles, None)
        .err()
        .unwrap();
    assert!(
        error.to_string().contains("areas, places, roads"),
        "{error}"
    );
}
