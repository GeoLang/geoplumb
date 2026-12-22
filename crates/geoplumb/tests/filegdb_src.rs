use std::path::{Path, PathBuf};

use geoplumb::elements::{VecSrc, filegdb_layers, read_filegdb_layer};
use geoplumb::{Bbox, Crs};
use serde_json::Value;
use topoi_core::Coord;
use topoi_core::geojson::{Feature, FeatureGeometry, FeatureId};

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/filegdb_fixture/fixture.gdb")
}

fn square(x: f64, y: f64, side: f64) -> Vec<Coord> {
    // esri writes outer rings clockwise, from the lower left corner up
    vec![
        Coord::new(x, y),
        Coord::new(x, y + side),
        Coord::new(x + side, y + side),
        Coord::new(x + side, y),
        Coord::new(x, y),
    ]
}

fn polygon_rings(feature: &Feature) -> Vec<Vec<Vec<Coord>>> {
    let Some(FeatureGeometry::MultiPolygon(polygons)) = &feature.geometry else {
        panic!(
            "a parcel reads as a multipolygon, got {:?}",
            feature.geometry
        );
    };
    polygons
        .polygons()
        .iter()
        .map(|polygon| {
            std::iter::once(polygon.exterior())
                .chain(polygon.interiors())
                .map(|ring| ring.coords().to_vec())
                .collect()
        })
        .collect()
}

#[test]
fn lists_the_layers_without_the_system_tables() {
    assert_eq!(filegdb_layers(&fixture()).unwrap(), ["parcels", "roads"]);
}

#[test]
fn reads_parcels_with_a_lake_island_and_rings_touching_another_ring() {
    let layer = read_filegdb_layer(&fixture(), "parcels").unwrap();
    assert_eq!(layer.crs.as_ref().and_then(Crs::epsg), Some(32632));
    let features = &layer.collection.features;
    assert_eq!(features.len(), 3, "the deleted parcel is skipped");

    let lake = &features[0];
    assert_eq!(lake.properties["name"], Value::from("lake"));
    assert_eq!(lake.properties["code"], Value::from(7));
    assert_eq!(lake.properties["area"], Value::from(9600.0));
    assert_eq!(
        lake.properties["surveyed"],
        Value::from("2024-03-09T14:30:05+00:00")
    );
    let lake_hole = vec![
        Coord::new(500020.0, 5000020.0),
        Coord::new(500080.0, 5000020.0),
        Coord::new(500080.0, 5000080.0),
        Coord::new(500020.0, 5000080.0),
        Coord::new(500020.0, 5000020.0),
    ];
    assert_eq!(
        polygon_rings(lake),
        [
            vec![square(500000.0, 5000000.0, 100.0), lake_hole],
            vec![square(500040.0, 5000040.0, 20.0)],
        ]
    );

    let notch = &features[1];
    assert_eq!(notch.properties["code"], Value::from(-3));
    assert_eq!(notch.properties["surveyed"], Value::Null);
    let notch_hole = vec![
        Coord::new(501000.0, 5000050.0),
        Coord::new(501050.0, 5000020.0),
        Coord::new(501050.0, 5000080.0),
        Coord::new(501000.0, 5000050.0),
    ];
    assert_eq!(
        polygon_rings(notch),
        [vec![square(501000.0, 5000000.0, 100.0), notch_hole]]
    );

    // the island's first vertex lies on the inner edge of the u's right arm, which a crossing count reads as inside
    let harbour = &features[2];
    let u = [
        (502000.0, 5000000.0),
        (502000.0, 5000100.0),
        (502030.0, 5000100.0),
        (502030.0, 5000030.0),
        (502070.0, 5000030.0),
        (502070.0, 5000100.0),
        (502100.0, 5000100.0),
        (502100.0, 5000000.0),
        (502000.0, 5000000.0),
    ];
    let island = [
        (502070.0, 5000060.0),
        (502060.0, 5000050.0),
        (502050.0, 5000060.0),
        (502060.0, 5000070.0),
        (502070.0, 5000060.0),
    ];
    let ring = |points: &[(f64, f64)]| {
        points
            .iter()
            .map(|&(x, y)| Coord::new(x, y))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        polygon_rings(harbour),
        [vec![ring(&u)], vec![ring(&island)]]
    );
}

#[test]
fn reports_the_declared_field_types_geometry_type_and_stored_extent() {
    let parcels = read_filegdb_layer(&fixture(), "parcels").unwrap();
    assert_eq!(parcels.ogr_geometry_type, "MultiPolygon");
    assert_eq!(
        parcels.ogr_field_types,
        [
            ("name".to_string(), "String"),
            ("code".to_string(), "Integer(Int16)"),
            ("area".to_string(), "Real"),
            ("surveyed".to_string(), "DateTime"),
        ]
    );
    // gdal's OpenFileGDB reports the stored extent, which still covers the deleted parcel
    assert_eq!(
        parcels.extent,
        Some(Bbox::new(0.0, 0.0, 502100.0, 5000100.0))
    );
}

#[test]
fn reads_a_road_of_two_parts_as_one_multilinestring() {
    let roads = read_filegdb_layer(&fixture(), "roads").unwrap();
    assert_eq!(roads.ogr_geometry_type, "MultiLineString");
    let [road] = roads.collection.features.as_slice() else {
        panic!("one road");
    };
    assert_eq!(road.properties["lanes"], Value::from(2));
    let Some(FeatureGeometry::MultiLineString(lines)) = &road.geometry else {
        panic!("a road reads as a multilinestring, got {:?}", road.geometry);
    };
    let parts: Vec<Vec<Coord>> = lines
        .linestrings()
        .iter()
        .map(|line| line.coords().to_vec())
        .collect();
    assert_eq!(
        parts,
        [
            vec![
                Coord::new(500000.0, 5000000.0),
                Coord::new(500100.0, 5000100.0)
            ],
            vec![
                Coord::new(500200.0, 5000000.0),
                Coord::new(500300.0, 5000000.0),
                Coord::new(500300.0, 5000100.0),
            ],
        ]
    );
}

#[test]
fn a_source_without_a_layer_names_the_layers_to_choose_from() {
    let error = VecSrc::from_filegdb(&fixture(), None, None)
        .err()
        .expect("two layers need a layer name")
        .to_string();
    assert!(error.contains("parcels, roads"), "{error}");
    assert!(VecSrc::from_filegdb(&fixture(), Some("roads"), None).is_ok());
    let missing = read_filegdb_layer(&fixture(), "rivers")
        .err()
        .expect("no rivers layer")
        .to_string();
    assert!(missing.contains("no layer rivers"), "{missing}");
}

#[test]
fn the_object_id_is_the_feature_id_past_a_deleted_row() {
    let parcels = read_filegdb_layer(&fixture(), "parcels").unwrap();
    let ids: Vec<Option<FeatureId>> = parcels
        .collection
        .features
        .iter()
        .map(|f| f.id.clone())
        .collect();
    assert_eq!(ids, [1, 3, 4].map(|id| Some(FeatureId::from(id))));
}
