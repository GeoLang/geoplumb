use std::path::{Path, PathBuf};

use geoplumb::Crs;
use geoplumb::elements::{OgrLayer, VecSrc, read_gml};
use serde_json::{Value, json};
use topoi_core::geojson::FeatureGeometry;
use topoi_core::{Coord, LineString, MultiPoint, Point, Polygon, Ring};

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/gml_fixture")
        .join(name)
}

fn layer(file: &str, name: &str) -> OgrLayer {
    read_gml(&fixture(file)).unwrap().read_layer(name).unwrap()
}

fn value<'a>(layer: &'a OgrLayer, feature: usize, field: &str) -> &'a Value {
    &layer.collection.features[feature].properties[field]
}

fn coords(pairs: &[(f64, f64)]) -> Vec<Coord> {
    pairs.iter().map(|&(x, y)| Coord::new(x, y)).collect()
}

#[test]
fn each_feature_type_is_a_layer_with_fields_typed_as_gdal_types_them() {
    let file = read_gml(&fixture("wfs20.gml")).unwrap();
    assert_eq!(file.layer_names(), ["parcel", "road"]);
    let parcels = file.read_layer("parcel").unwrap();
    let types: Vec<(&str, &str)> = parcels
        .ogr_field_types
        .iter()
        .map(|(name, kind)| (name.as_str(), *kind))
        .collect();
    assert_eq!(
        types,
        [
            ("gml_id", "String"),
            ("lowerCorner", "String"),
            ("upperCorner", "String"),
            ("code", "Integer64"),
            ("area", "Real"),
            ("area_uom", "String"),
            ("open", "Integer(Boolean)"),
            ("surveyed", "Date"),
            ("updated", "DateTime"),
            ("name", "String"),
            ("tag", "StringList"),
            ("note", "String"),
        ]
    );
    assert_eq!(value(&parcels, 0, "gml_id"), &json!("parcel.1"));
    assert_eq!(value(&parcels, 0, "code"), &json!(12));
    assert_eq!(value(&parcels, 1, "code"), &json!(3_000_000_000_i64));
    assert_eq!(value(&parcels, 0, "area_uom"), &json!("m2"));
    assert_eq!(value(&parcels, 1, "open"), &json!(false));
    assert_eq!(
        value(&parcels, 0, "updated"),
        &json!("2021-02-03T04:05:06Z")
    );
    assert_eq!(
        value(&parcels, 1, "updated"),
        &json!("2021-02-03T04:05:06.500+01:00")
    );
    assert_eq!(value(&parcels, 0, "tag"), &json!(["a", "b"]));
    assert_eq!(value(&parcels, 0, "note"), &Value::Null);
    assert_eq!(value(&parcels, 1, "name"), &Value::Null);
    // polygon and multipolygon merge to the unknown type, as ogr's OGRMergeGeometryTypesEx merges them
    assert_eq!(parcels.ogr_geometry_type, "Geometry");
}

#[test]
fn urn_epsg_4326_coordinates_are_read_latitude_first() {
    let parcels = layer("wfs20.gml", "parcel");
    assert_eq!(parcels.crs.as_ref().and_then(Crs::epsg), Some(4326));
    assert_eq!(
        parcels.collection.features[0].geometry,
        Some(FeatureGeometry::Polygon(Polygon::new(
            Ring::new(coords(&[
                (7.0, 46.0),
                (8.0, 46.0),
                (8.0, 47.0),
                (7.0, 47.0),
                (7.0, 46.0)
            ])),
            vec![Ring::new(coords(&[
                (7.2, 46.2),
                (7.2, 46.4),
                (7.4, 46.4),
                (7.2, 46.2)
            ]))],
        )))
    );
    let roads = layer("wfs20.gml", "road");
    assert_eq!(roads.ogr_geometry_type, "LineString");
    assert_eq!(
        roads.collection.features[0].geometry,
        Some(FeatureGeometry::LineString(LineString::new(coords(&[
            (7.0, 46.0),
            (7.5, 46.5),
            (7.5, 47.0)
        ]))))
    );
}

#[test]
fn gml2_coordinates_and_fids_read_as_gdal_reads_them() {
    let sites = layer("gml2.gml", "site");
    assert_eq!(sites.crs.as_ref().and_then(Crs::epsg), Some(32632));
    assert_eq!(sites.ogr_field_types[0], ("fid".to_string(), "String"));
    assert_eq!(value(&sites, 0, "fid"), &json!("site.7"));
    assert_eq!(value(&sites, 0, "label"), &json!("north "));
    // gdal types the column from its other values and reads whitespace as 0
    assert_eq!(value(&sites, 0, "height"), &json!(0));
    assert_eq!(value(&sites, 1, "at"), &json!("13:00:00.500"));
    assert_eq!(
        sites.collection.features[0].geometry,
        Some(FeatureGeometry::Point(Point::new(500000.0, 5200000.0)))
    );
    assert_eq!(
        sites.collection.features[1].geometry,
        Some(FeatureGeometry::MultiPoint(MultiPoint::new(vec![
            Point::new(500100.0, 5200100.0),
            Point::new(500200.0, 5200200.0)
        ])))
    );
}

#[test]
fn the_source_needs_a_layer_name_when_the_file_holds_two() {
    let error = VecSrc::from_gml(&fixture("wfs20.gml"), None, None)
        .err()
        .unwrap()
        .to_string();
    assert!(error.contains("parcel, road"), "{error}");
    assert!(VecSrc::from_gml(&fixture("gml2.gml"), None, None).is_ok());
}

#[test]
fn a_circular_arc_fails_its_layer() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("arc.gml");
    std::fs::write(
        &path,
        r#"<?xml version="1.0"?>
<ogr:FeatureCollection xmlns:ogr="http://ogr.maptools.org/" xmlns:gml="http://www.opengis.net/gml">
<gml:featureMember><ogr:a><ogr:g><gml:Curve><gml:segments><gml:Arc><gml:posList>0 0 1 1 2 0</gml:posList></gml:Arc></gml:segments></gml:Curve></ogr:g></ogr:a></gml:featureMember>
</ogr:FeatureCollection>"#,
    )
    .unwrap();
    let error = read_gml(&path)
        .unwrap()
        .read_layer("a")
        .err()
        .unwrap()
        .to_string();
    assert!(error.contains("arcs are not read"), "{error}");
}
