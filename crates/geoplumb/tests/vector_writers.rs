use std::path::{Path, PathBuf};

use geoplumb::elements::{
    geojson_crs, read_shapefile, write_geojson_layer, write_postgis_table, write_rfc7946_layer,
    write_shapefile,
};
use geoplumb::{Crs, VectorFeature};
use serde_json::{Value, json};
use topoi_core::geojson::{FeatureGeometry, read_geojson};
use topoi_core::{Coord, LineString, MultiPoint, MultiPolygon, Point, Polygon, Ring};

const EASTING: f64 = 500_000.0;
const NORTHING: f64 = 5_200_000.0;

fn counterclockwise_square(min_x: f64, min_y: f64, side: f64) -> Ring {
    Ring::new(vec![
        Coord::new(min_x, min_y),
        Coord::new(min_x + side, min_y),
        Coord::new(min_x + side, min_y + side),
        Coord::new(min_x, min_y + side),
        Coord::new(min_x, min_y),
    ])
}

fn clockwise(ring: &Ring) -> Ring {
    Ring::new(ring.coords().iter().rev().copied().collect())
}

fn feature(id: u64, geometry: FeatureGeometry, properties: Value) -> VectorFeature {
    VectorFeature {
        id,
        geometry,
        properties: serde_json::from_value(properties).unwrap(),
    }
}

fn point(x: f64, y: f64) -> FeatureGeometry {
    FeatureGeometry::Point(Point::new(x, y))
}

fn utm() -> Crs {
    Crs::from_epsg(32632).unwrap()
}

fn written(dir: &Path, features: &[VectorFeature]) -> PathBuf {
    let path = dir.join("out.shp");
    write_shapefile(&path, features, &utm()).unwrap();
    path
}

struct DbfField {
    name: String,
    type_letter: char,
    width: usize,
    decimals: usize,
}

struct Dbf {
    fields: Vec<DbfField>,
    records: Vec<Vec<String>>,
}

fn read_dbf(shp: &Path) -> Dbf {
    let bytes = std::fs::read(shp.with_extension("dbf")).unwrap();
    let length_at = |at: usize| usize::from(u16::from_le_bytes([bytes[at], bytes[at + 1]]));
    let (header_length, record_length) = (length_at(8), length_at(10));
    let fields: Vec<DbfField> = bytes[32..header_length - 1]
        .chunks(32)
        .map(|descriptor| DbfField {
            name: String::from_utf8(descriptor[..11].to_vec())
                .unwrap()
                .trim_end_matches('\0')
                .to_string(),
            type_letter: char::from(descriptor[11]),
            width: usize::from(descriptor[16]),
            decimals: usize::from(descriptor[17]),
        })
        .collect();
    let records = bytes[header_length..bytes.len() - 1]
        .chunks(record_length)
        .map(|record| {
            let mut at = 1;
            fields
                .iter()
                .map(|field| {
                    let text = &record[at..at + field.width];
                    at += field.width;
                    String::from_utf8(text.to_vec()).unwrap()
                })
                .collect()
        })
        .collect();
    Dbf { fields, records }
}

#[test]
fn a_written_shapefile_reads_back_with_its_crs_values_holes_and_parts() {
    let dir = tempfile::tempdir().unwrap();
    let shell = counterclockwise_square(EASTING, NORTHING, 100.0);
    let hole = counterclockwise_square(EASTING + 20.0, NORTHING + 20.0, 20.0);
    let island = counterclockwise_square(EASTING + 300.0, NORTHING, 50.0);
    let features = [
        feature(
            7,
            FeatureGeometry::Polygon(Polygon::new(shell.clone(), vec![hole.clone()])),
            json!({"name": "Zürich 東京", "count": 3, "total": 5_000_000_000_i64, "depth": 1.5, "open": true}),
        ),
        feature(
            9,
            FeatureGeometry::MultiPolygon(MultiPolygon::new(vec![
                Polygon::new(shell.clone(), vec![]),
                Polygon::new(island.clone(), vec![]),
            ])),
            json!({"name": null, "count": null, "total": null, "depth": null, "open": false}),
        ),
    ];
    let path = written(dir.path(), &features);

    let (collection, crs) = read_shapefile(&path, None).unwrap();
    assert_eq!(crs, utm());
    let [holed, parts] = &collection.features[..] else {
        panic!("{} features", collection.features.len());
    };
    assert_eq!(holed.properties["name"], json!("Zürich 東京"));
    assert_eq!(holed.properties["count"], json!(3));
    assert_eq!(holed.properties["total"], json!(5_000_000_000_i64));
    assert_eq!(holed.properties["depth"], json!(1.5));
    assert_eq!(holed.properties["open"], json!(true));
    assert_eq!(parts.properties["open"], json!(false));
    for field in ["name", "count", "total", "depth"] {
        assert_eq!(parts.properties[field], Value::Null, "{field}");
    }
    let Some(FeatureGeometry::Polygon(polygon)) = &holed.geometry else {
        panic!("{:?}", holed.geometry);
    };
    assert_eq!(polygon.exterior(), &clockwise(&shell));
    assert_eq!(polygon.interiors(), [hole]);
    let Some(FeatureGeometry::MultiPolygon(polygons)) = &parts.geometry else {
        panic!("{:?}", parts.geometry);
    };
    let exteriors: Vec<&Ring> = polygons.polygons().iter().map(Polygon::exterior).collect();
    assert_eq!(exteriors, [&clockwise(&shell), &clockwise(&island)]);
    assert_eq!(
        std::fs::read_to_string(path.with_extension("cpg")).unwrap(),
        "UTF-8"
    );
}

#[test]
fn dbf_fields_have_gdal_s_types_and_widths_and_grow_to_the_longest_value() {
    let dir = tempfile::tempdir().unwrap();
    let long_text = "é".repeat(60);
    let features = [
        feature(
            0,
            point(1.0, 2.0),
            json!({"bool": true, "int": 1, "int64": 5_000_000_000_i64, "real": 0.5, "text": "a", "wide": -2_147_483_648_i64, "none": null}),
        ),
        feature(
            1,
            point(3.0, 4.0),
            json!({"int64": i64::MIN, "text": long_text}),
        ),
    ];
    let dbf = read_dbf(&written(dir.path(), &features));
    let fields: Vec<(&str, char, usize, usize)> = dbf
        .fields
        .iter()
        .map(|field| {
            (
                field.name.as_str(),
                field.type_letter,
                field.width,
                field.decimals,
            )
        })
        .collect();
    assert_eq!(
        fields,
        [
            ("bool", 'L', 1, 0),
            ("int", 'N', 9, 0),
            ("int64", 'N', 20, 0),
            ("none", 'C', 80, 0),
            ("real", 'N', 24, 15),
            ("text", 'C', 120, 0),
            ("wide", 'N', 11, 0),
        ]
    );
    let nulls: Vec<&str> = [0, 1, 4]
        .map(|column| dbf.records[1][column].as_str())
        .to_vec();
    assert_eq!(nulls, ["?", "*********", "************************"]);
}

#[test]
fn field_names_are_cut_trimmed_and_numbered_as_ogr2ogr_names_them() {
    let dir = tempfile::tempdir().unwrap();
    let properties = json!({
        "NAME": 0, "name": 0, "population_a": 0, "population_b": 0, "population_c": 0,
        "averyveryé": 0, "x.y:z": 0, "nine char ten": 0
    });
    let path = dir.path().join("out.shp");
    let features = [feature(0, point(1.0, 2.0), properties)];
    let renamed = write_shapefile(&path, &features, &utm()).unwrap();
    let names: Vec<String> = read_dbf(&path)
        .fields
        .into_iter()
        .map(|field| field.name)
        .collect();
    assert_eq!(
        names,
        [
            "NAME",
            "averyvery",
            "name2",
            "nine char",
            "population",
            "populati_1",
            "populati_2",
            "x.y_z"
        ]
    );
    let renamed: Vec<&str> = renamed
        .iter()
        .map(|field| field.property.as_str())
        .collect();
    assert_eq!(
        renamed,
        [
            "averyveryé",
            "name",
            "nine char ten",
            "population_a",
            "population_b",
            "population_c",
            "x.y:z"
        ]
    );
}

#[test]
fn every_real_value_reads_back_equal_where_15_decimals_lose_it() {
    let values = [
        1.5,
        -123_456_789.123,
        0.123_456_789_012_345_68,
        1.234_567_890_123_4e-10,
        1e24,
        -1.797_693_134_862_315_7e308,
        5e-324,
    ];
    let dir = tempfile::tempdir().unwrap();
    let features: Vec<VectorFeature> = values
        .iter()
        .enumerate()
        .map(|(index, value)| feature(index as u64, point(1.0, 2.0), json!({ "value": value })))
        .collect();
    let dbf = read_dbf(&written(dir.path(), &features));
    let read: Vec<f64> = dbf
        .records
        .iter()
        .map(|record| record[0].trim().parse().unwrap())
        .collect();
    assert_eq!(read, values);
    // gdal's %24.15f
    assert_eq!(dbf.records[0][0], "       1.500000000000000");
}

#[test]
fn an_empty_geometry_is_a_null_shape_that_leaves_the_extent_alone() {
    let dir = tempfile::tempdir().unwrap();
    let features = [
        feature(
            0,
            FeatureGeometry::MultiPolygon(MultiPolygon::new(vec![])),
            json!({"name": "nowhere"}),
        ),
        feature(
            1,
            FeatureGeometry::Polygon(Polygon::new(
                counterclockwise_square(EASTING, NORTHING, 100.0),
                vec![],
            )),
            json!({"name": "somewhere"}),
        ),
    ];
    let bytes = std::fs::read(written(dir.path(), &features)).unwrap();
    // record 1 starts past the 100 byte header: its number, its length of 2 words, shape type 0
    assert_eq!(bytes[100..112], [0, 0, 0, 1, 0, 0, 0, 2, 0, 0, 0, 0]);
    let bounds: Vec<f64> = bytes[36..68]
        .chunks(8)
        .map(|bound| f64::from_le_bytes(bound.try_into().unwrap()))
        .collect();
    assert_eq!(
        bounds,
        [EASTING, NORTHING, EASTING + 100.0, NORTHING + 100.0]
    );
}

#[test]
fn a_layer_without_properties_gets_the_field_of_record_numbers_gdal_gives_it() {
    let dir = tempfile::tempdir().unwrap();
    let features = [
        feature(5, point(1.0, 2.0), json!({})),
        feature(6, point(3.0, 4.0), json!({})),
    ];
    let dbf = read_dbf(&written(dir.path(), &features));
    assert_eq!(dbf.fields[0].name, "FID");
    assert_eq!(dbf.records, [["          0"], ["          1"]]);
}

#[test]
fn a_shapefile_refuses_what_it_has_no_place_for() {
    let line = FeatureGeometry::LineString(LineString::new(vec![
        Coord::new(0.0, 0.0),
        Coord::new(1.0, 1.0),
    ]));
    let points = FeatureGeometry::MultiPoint(MultiPoint::new(vec![Point::new(1.0, 2.0)]));
    let cases = [
        (
            vec![
                feature(0, point(1.0, 2.0), json!({})),
                feature(1, line, json!({})),
            ],
            "features 0 and 1 are of two shape types",
        ),
        (
            vec![
                feature(0, point(1.0, 2.0), json!({})),
                feature(1, points, json!({})),
            ],
            "features 0 and 1 are of two shape types",
        ),
        (
            vec![feature(
                0,
                FeatureGeometry::GeometryCollection(vec![point(1.0, 2.0)]),
                json!({}),
            )],
            "feature 0 is a geometry collection",
        ),
        (
            vec![feature(
                3,
                point(1.0, 2.0),
                json!({"note": "x".repeat(255)}),
            )],
            "property note of feature 3 is 255 bytes",
        ),
        (
            vec![feature(3, point(1.0, 2.0), json!({"note": "a\0b"}))],
            "property note of feature 3 has a NUL",
        ),
        (
            vec![feature(3, point(f64::NAN, 2.0), json!({}))],
            "feature 3 has a coordinate that is not a finite number",
        ),
    ];
    let dir = tempfile::tempdir().unwrap();
    for (features, problem) in cases {
        let error = write_shapefile(&dir.path().join("out.shp"), &features, &utm())
            .err()
            .expect(problem)
            .to_string();
        assert!(error.contains(problem), "{error}");
    }
}

#[test]
fn a_geojson_layer_names_its_crs_and_reads_back_in_it() {
    let features = || vec![feature(0, point(EASTING, NORTHING), json!({"a": 1}))];
    let write = |crs: &Crs| {
        let mut text = Vec::new();
        write_geojson_layer(&mut text, "sites", features(), crs)
            .map(|()| String::from_utf8(text).unwrap())
    };
    let text = write(&utm()).unwrap();
    let parsed: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(parsed["name"], "sites");
    assert_eq!(
        parsed["crs"],
        json!({"type": "name", "properties": {"name": "urn:ogc:def:crs:EPSG::32632"}})
    );
    assert_eq!(parsed["features"].as_array().unwrap().len(), 1);
    assert_eq!(geojson_crs(&text).unwrap(), utm());

    let text = write(&Crs::wgs84()).unwrap();
    assert!(text.contains("urn:ogc:def:crs:OGC:1.3:CRS84"), "{text}");
    assert_eq!(geojson_crs(&text).unwrap(), Crs::wgs84());

    let local = Crs::parse("+proj=laea +lat_0=50 +lon_0=10 +datum=WGS84 +units=m").unwrap();
    let error = write(&local).unwrap_err().to_string();
    assert!(error.contains("no EPSG code"), "{error}");
}

#[test]
fn geojson_without_a_crs_member_is_lon_lat_and_an_unknown_one_is_refused() {
    let collection = |crs: &str| format!(r#"{{"type":"FeatureCollection",{crs}"features":[]}}"#);
    for crs in ["", r#""crs":null,"#] {
        assert_eq!(geojson_crs(&collection(crs)).unwrap(), Crs::wgs84());
    }
    let unknown = r#""crs":{"type":"name","properties":{"name":"urn:ogc:def:crs:EPSG::1"}},"#;
    let error = geojson_crs(&collection(unknown)).unwrap_err().to_string();
    assert!(error.contains("urn:ogc:def:crs:EPSG::1"), "{error}");
}

#[test]
fn an_rfc7946_layer_has_counterclockwise_exteriors_and_no_crs_member() {
    let shell = counterclockwise_square(5.0, 45.0, 1.0);
    let hole = counterclockwise_square(5.2, 45.2, 0.2);
    let polygon = Polygon::new(clockwise(&shell), vec![hole.clone()]);
    let mut text = Vec::new();
    let features = vec![feature(0, FeatureGeometry::Polygon(polygon), json!({}))];
    write_rfc7946_layer(&mut text, "sites", features).unwrap();
    let text = String::from_utf8(text).unwrap();
    let parsed: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(parsed.get("crs"), None);
    let collection = read_geojson(&text).unwrap();
    assert_eq!(
        collection.features[0].geometry,
        Some(FeatureGeometry::Polygon(Polygon::new(
            shell,
            vec![clockwise(&hole)]
        )))
    );

    let features = vec![feature(4, point(180.5, 10.0), json!({}))];
    let error = write_rfc7946_layer(&mut Vec::new(), "sites", features)
        .unwrap_err()
        .to_string();
    assert!(error.contains("feature 4 reaches outside"), "{error}");
}

#[test]
fn a_postgis_output_with_a_password_in_the_connection_string_is_refused() {
    let error = write_postgis_table("host=localhost password=secret", "t", &[], &utm())
        .unwrap_err()
        .to_string();
    assert!(error.contains("PGPASSWORD"), "{error}");
    assert!(!error.contains("secret"), "{error}");
}
