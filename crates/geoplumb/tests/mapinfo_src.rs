use std::path::{Path, PathBuf};

use geoplumb::Crs;
use geoplumb::elements::read_mapinfo;
use geoplumb::elements::vector::VecSrc;
use serde_json::{Value, json};
use topoi_core::Coord;
use topoi_core::geojson::{FeatureGeometry, FeatureId};

fn write_mif(directory: &Path, name: &str, mif: &[u8], mid: Option<&[u8]>) -> PathBuf {
    let path = directory.join(format!("{name}.mif"));
    std::fs::write(&path, mif).unwrap();
    if let Some(mid) = mid {
        std::fs::write(directory.join(format!("{name}.mid")), mid).unwrap();
    }
    path
}

const OBJECTS: &[u8] = b"Version 300
Charset \"Neutral\"
Delimiter \",\"
Columns 1
  id Integer
Data

NONE
Point 1 2
    Symbol (35,0,12)
Line 0 0 3 4
Pline Multiple 2
  2
0 0
1 1
  3
2 2
3 3
4 4
    Pen (1,2,0)
Region 2
  5
0 0
10 0
10 10
0 10
0 0
  4
2 2
4 2
4 4
2 2
    Brush (2,16777215,16777215)
Rect 0 0 4 2
RoundRect 0 0 4 2 1
Ellipse 0 0 4 2
Arc 0 0 4 2
  0 90
Text \"label\"
  1 1 3 2
  Angle 30
Multipoint 2
  5 6
  7 8
Collection 2
  Pline 2
0 0
1 0
  Multipoint 1
9 9
";

fn exterior(geometry: &Option<FeatureGeometry>) -> Vec<Coord> {
    let Some(FeatureGeometry::Polygon(polygon)) = geometry else {
        panic!("a polygon, got {geometry:?}");
    };
    polygon.exterior().coords().to_vec()
}

#[test]
fn every_object_type_builds_the_geometry_gdal_builds() {
    let directory = tempfile::tempdir().unwrap();
    let mid: String = (1..=12).map(|id| format!("{id}\n")).collect();
    let path = write_mif(directory.path(), "objects", OBJECTS, Some(mid.as_bytes()));

    let layer = read_mapinfo(&path).unwrap();

    assert_eq!(layer.ogr_geometry_type, "Geometry");
    assert!(layer.crs.is_none());
    let extent = layer.extent.unwrap();
    assert_eq!(
        [extent.min_x, extent.min_y, extent.max_x, extent.max_y],
        [0.0, 0.0, 10.0, 10.0]
    );
    let features = &layer.collection.features;
    assert_eq!(features.len(), 12);
    for (index, feature) in features.iter().enumerate() {
        assert_eq!(feature.properties["id"], json!(index + 1), "fid order");
    }
    assert!(features[0].geometry.is_none());
    assert_eq!(
        features[1].geometry,
        Some(FeatureGeometry::Point(topoi_core::Point::new(1.0, 2.0)))
    );
    let Some(FeatureGeometry::MultiLineString(lines)) = &features[3].geometry else {
        panic!("a multilinestring, got {:?}", features[3].geometry);
    };
    assert_eq!(lines.linestrings().len(), 2);
    let Some(FeatureGeometry::Polygon(region)) = &features[4].geometry else {
        panic!("a polygon with a hole, got {:?}", features[4].geometry);
    };
    assert_eq!(region.interiors().len(), 1);
    assert_eq!(exterior(&features[5].geometry).len(), 5);
    let rounded = exterior(&features[6].geometry);
    assert_eq!(rounded.len(), 185);
    assert_eq!(rounded[0], Coord::new(0.0, 0.5000000000000001));
    assert_eq!(
        rounded[1],
        Coord::new(0.00031858717150418103, 0.48215383308050974)
    );
    let ellipse = exterior(&features[7].geometry);
    assert_eq!(ellipse.len(), 182);
    assert_eq!(
        ellipse[1],
        Coord::new(3.9987680046112084, 1.0350943860985247)
    );
    let Some(FeatureGeometry::LineString(arc)) = &features[8].geometry else {
        panic!("a linestring, got {:?}", features[8].geometry);
    };
    assert_eq!(arc.coords().len(), 47);
    assert_eq!(arc.coords()[0], Coord::new(4.0, 1.0));
    assert_eq!(
        arc.coords()[1],
        Coord::new(3.9987816540381917, 1.034899496702501)
    );
    assert_eq!(arc.coords()[46], Coord::new(2.0, 2.0));
    assert_eq!(
        features[9].geometry,
        Some(FeatureGeometry::Point(topoi_core::Point::new(1.5, 1.0)))
    );
    let Some(FeatureGeometry::MultiPoint(points)) = &features[10].geometry else {
        panic!("a multipoint, got {:?}", features[10].geometry);
    };
    assert_eq!(points.points()[1].0, Coord::new(7.0, 8.0));
    let Some(FeatureGeometry::GeometryCollection(members)) = &features[11].geometry else {
        panic!("a collection, got {:?}", features[11].geometry);
    };
    assert!(matches!(
        members.as_slice(),
        [
            FeatureGeometry::LineString(_),
            FeatureGeometry::MultiPoint(_)
        ]
    ));
}

#[test]
fn every_field_type_reads_as_gdal_converts_it() {
    let directory = tempfile::tempdir().unwrap();
    let mif = b"Version 900
Charset \"WindowsLatin1\"
Delimiter \",\"
Columns 10
  field1 Char(10)
  Field2 Integer
  Field3 Smallint
  Field4 LargeInt
  Field5 Float
  Field6 Decimal(10, 2)
  Field7 Date
  Field8 Time
  Field9 DateTime
  Field10 Logical
Data

none
none
";
    let mid =
        b"\"t\xe9st\",120,12345,123456789012345,12.34,12.34,20221231,235900000,20220323145600000,T
\"x\",-7abc,0,0,0,0,2022123,,20220323145600999,F
";
    let path = write_mif(directory.path(), "fields", mif, Some(mid));

    let layer = read_mapinfo(&path).unwrap();

    let types: Vec<(&str, &str)> = layer
        .ogr_field_types
        .iter()
        .map(|(name, kind)| (name.as_str(), *kind))
        .collect();
    assert_eq!(
        types,
        [
            ("field1", "String"),
            ("Field2", "Integer"),
            ("Field3", "Integer"),
            ("Field4", "Integer64"),
            ("Field5", "Real"),
            ("Field6", "Real"),
            ("Field7", "Date"),
            ("Field8", "Time"),
            ("Field9", "DateTime"),
            ("Field10", "Integer(Boolean)"),
        ]
    );
    let [first, second] = layer.collection.features.as_slice() else {
        panic!("two features");
    };
    assert_eq!(first.properties["field1"], json!("tést"));
    assert_eq!(first.properties["Field4"], json!(123456789012345_i64));
    assert_eq!(first.properties["Field6"], json!(12.34));
    assert_eq!(first.properties["Field7"], json!("2022-12-31"));
    assert_eq!(first.properties["Field8"], json!("23:59:00"));
    assert_eq!(first.properties["Field9"], json!("2022-03-23T14:56:00"));
    assert_eq!(first.properties["Field10"], json!(true));
    assert_eq!(second.properties["Field2"], json!(-7));
    // gdal's mitab reads mid dates only in their compact form
    assert_eq!(second.properties["Field7"], Value::Null);
    assert_eq!(second.properties["Field8"], Value::Null);
    assert_eq!(
        second.properties["Field9"],
        json!("2022-03-23T14:56:00.999")
    );
    assert_eq!(second.properties["Field10"], json!(false));
}

#[test]
fn a_windows_cyrillic_charset_decodes_field_names_and_values() {
    let directory = tempfile::tempdir().unwrap();
    let mif = b"Version 300
Charset \"WindowsCyrillic\"
Delimiter \",\"
Columns 1
  \xcf\xee\xeb\xe5 Char(20)
Data
Point 1 2
";
    let path = write_mif(
        directory.path(),
        "cyrillic",
        mif,
        Some(b"\"\xc7\xed\xe0\xf7\xe5\xed\xe8\xe5\"\n"),
    );

    let layer = read_mapinfo(&path).unwrap();

    assert_eq!(layer.ogr_field_types[0].0, "Поле");
    assert_eq!(
        layer.collection.features[0].properties["Поле"],
        json!("Значение")
    );
}

#[test]
fn a_declared_delimiter_splits_mid_records_around_quoted_values() {
    let directory = tempfile::tempdir().unwrap();
    let mif = b"Version 300
Delimiter \"::\"
Columns 2
  name Char(20)
  count Integer
Data
NONE
NONE
";
    let mid = b"\"a::b\"::7\n\"two\nlines\"::-3::\n";
    let path = write_mif(directory.path(), "delimited", mif, Some(mid));

    let layer = read_mapinfo(&path).unwrap();

    let values: Vec<(&Value, &Value)> = layer
        .collection
        .features
        .iter()
        .map(|feature| (&feature.properties["name"], &feature.properties["count"]))
        .collect();
    assert_eq!(
        values,
        [
            (&json!("a::b"), &json!(7)),
            (&json!("two\nlines"), &json!(-3))
        ]
    );
}

#[test]
fn a_mif_without_its_mid_reads_every_field_unset() {
    let directory = tempfile::tempdir().unwrap();
    let mif = b"Version 300
Delimiter \",\"
Columns 1
  name Char(20)
Data
Point 1 2
Point 3 4
";
    let path = write_mif(directory.path(), "lonely", mif, None);

    let layer = read_mapinfo(&path).unwrap();

    assert_eq!(layer.collection.features.len(), 2);
    assert!(
        layer
            .collection
            .features
            .iter()
            .all(|feature| feature.properties["name"] == Value::Null)
    );
}

#[test]
fn an_earth_coordsys_gives_the_crs_and_a_nonearth_file_needs_one_passed() {
    let directory = tempfile::tempdir().unwrap();
    let earth = write_mif(
        directory.path(),
        "earth",
        b"Version 300\nCoordSys Earth Projection 1, 104\nColumns 0\nData\nPoint 1 2\n",
        None,
    );
    let nonearth = write_mif(
        directory.path(),
        "plan",
        b"Version 300\nCoordSys NonEarth Units \"m\" Bounds (0, 0) (10, 10)\nColumns 0\nData\nPoint 1 2\n",
        None,
    );

    assert!(VecSrc::from_mapinfo(&earth, None).is_ok());
    assert!(read_mapinfo(&earth).unwrap().crs.is_some());
    let missing = VecSrc::from_mapinfo(&nonearth, None).err().unwrap();
    assert!(missing.to_string().contains("pass a crs"), "{missing}");
    assert!(VecSrc::from_mapinfo(&nonearth, Some(Crs::from_epsg(3857).unwrap())).is_ok());
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/mapinfo_fixture")
        .join(name)
}

fn bounds(layer: &geoplumb::elements::vector::OgrLayer) -> [f64; 4] {
    let extent = layer.extent.unwrap();
    [extent.min_x, extent.min_y, extent.max_x, extent.max_y]
}

fn names(layer: &geoplumb::elements::vector::OgrLayer) -> Vec<&str> {
    layer
        .collection
        .features
        .iter()
        .map(|feature| feature.properties["name"].as_str().unwrap())
        .collect()
}

#[test]
fn a_gdal_written_tab_reads_as_gdal_reads_it() {
    let layer = read_mapinfo(&fixture("objects.tab")).unwrap();

    assert_eq!(layer.ogr_geometry_type, "Geometry");
    assert!(layer.crs.is_some());
    assert_eq!(bounds(&layer), [0.0, 0.0, 10.0, 50.014516]);
    let types: Vec<(&str, &str)> = layer
        .ogr_field_types
        .iter()
        .map(|(name, kind)| (name.as_str(), *kind))
        .collect();
    assert_eq!(
        types,
        [
            ("name", "String"),
            ("count", "Integer"),
            ("small", "Integer"),
            ("big", "Integer64"),
            ("ratio", "Real"),
            ("amount", "Real"),
            ("day", "Date"),
            ("clock", "Time"),
            ("stamp", "DateTime"),
            ("flag", "Integer(Boolean)"),
        ]
    );
    // the fixture deletes its ninth record, which gdal skips
    assert_eq!(
        names(&layer),
        [
            "point",
            "label",
            "line",
            "pline",
            "multipline",
            "hole",
            "multipolygon",
            "none",
            "last"
        ]
    );
    let features = &layer.collection.features;
    let first = &features[0].properties;
    assert_eq!(first["count"], json!(-7));
    assert_eq!(first["small"], json!(12));
    assert_eq!(first["big"], json!(123456789012345_i64));
    assert_eq!(first["ratio"], json!(0.1));
    assert_eq!(first["amount"], json!(12.34));
    assert_eq!(first["day"], json!("2024-02-29"));
    assert_eq!(first["clock"], json!("23:59:58.500"));
    assert_eq!(first["stamp"], json!("2022-03-23T14:56:01.250"));
    assert_eq!(first["flag"], json!(true));
    assert_eq!(features[1].properties["day"], Value::Null);
    assert_eq!(
        features[0].geometry,
        Some(FeatureGeometry::Point(topoi_core::Point::new(2.5, 49.25)))
    );
    assert_eq!(
        features[1].geometry,
        Some(FeatureGeometry::Point(topoi_core::Point::new(
            2.9999995, 50.0
        )))
    );
    assert!(matches!(
        &features[4].geometry,
        Some(FeatureGeometry::MultiLineString(lines)) if lines.linestrings().len() == 2
    ));
    let Some(FeatureGeometry::Polygon(hole)) = &features[5].geometry else {
        panic!("a polygon, got {:?}", features[5].geometry);
    };
    assert_eq!(hole.interiors()[0].coords()[1], Coord::new(4.0, 2.0));
    let Some(FeatureGeometry::MultiPolygon(parts)) = &features[6].geometry else {
        panic!("a multipolygon, got {:?}", features[6].geometry);
    };
    assert_eq!(parts.polygons()[1].interiors().len(), 1);
    assert!(features[7].geometry.is_none());
    assert!(VecSrc::from_mapinfo(&fixture("objects.tab"), None).is_ok());
}

#[test]
fn compressed_coordinates_round_to_the_scale_as_gdal_rounds_them() {
    let layer = read_mapinfo(&fixture("compressed.tab")).unwrap();

    let features = &layer.collection.features;
    // one integer unit per decimetre puts the point at 49.3
    assert_eq!(
        features[0].geometry,
        Some(FeatureGeometry::Point(topoi_core::Point::new(2.5, 49.3)))
    );
    let Some(FeatureGeometry::LineString(pline)) = &features[3].geometry else {
        panic!("a linestring, got {:?}", features[3].geometry);
    };
    assert_eq!(
        pline.coords(),
        [
            Coord::new(0.0, 0.0),
            Coord::new(3.0, 4.0),
            Coord::new(5.0, 1.0)
        ]
    );
    let Some(FeatureGeometry::MultiPolygon(parts)) = &features[6].geometry else {
        panic!("a multipolygon, got {:?}", features[6].geometry);
    };
    assert_eq!(
        parts.polygons()[1].interiors()[0].coords(),
        [
            Coord::new(5.2, 5.1),
            Coord::new(5.8, 5.1),
            Coord::new(5.8, 5.7),
            Coord::new(5.2, 5.1)
        ]
    );
    assert_eq!(bounds(&layer), [0.0, 0.0, 10.0, 50.0]);
}

#[test]
fn mapinfo_objects_gdal_cannot_write_read_as_gdal_reads_them() {
    let layer = read_mapinfo(&fixture("all_geoms.tab")).unwrap();

    // gdal gives a NonEarth table an engineering crs, geoplumb gives it none
    assert!(layer.crs.is_none());
    assert_eq!(bounds(&layer), [-1.0, -1.0, 5.0, 6.0]);
    let features = &layer.collection.features;
    assert_eq!(features.len(), 16);
    assert_eq!(
        features[2].geometry,
        Some(FeatureGeometry::Point(topoi_core::Point::new(4.0, 5.0)))
    );
    let rounded = exterior(&features[8].geometry);
    assert_eq!(rounded.len(), 185);
    assert_eq!(rounded[0], Coord::new(-1.0, -0.49999999999999994));
    let ellipse = exterior(&features[9].geometry);
    assert_eq!(ellipse.len(), 182);
    assert_eq!(
        ellipse[1],
        Coord::new(0.9993840023056041, 0.03509438609852475)
    );
    let Some(FeatureGeometry::LineString(arc)) = &features[10].geometry else {
        panic!("a linestring, got {:?}", features[10].geometry);
    };
    assert_eq!(arc.coords().len(), 182);
    assert_eq!(arc.coords()[181], Coord::new(1.0, -2.4492935982947064e-16));
    assert_eq!(
        features[12].geometry,
        Some(FeatureGeometry::Point(topoi_core::Point::new(
            0.9999999999999999,
            1.0
        )))
    );
    assert!(matches!(
        &features[13].geometry,
        Some(FeatureGeometry::MultiPoint(points)) if points.points().len() == 2
    ));
    // gdal keeps a tab region ring open when the file stores it open
    assert_eq!(exterior(&features[14].geometry).len(), 4);
    let Some(FeatureGeometry::GeometryCollection(members)) = &features[15].geometry else {
        panic!("a collection, got {:?}", features[15].geometry);
    };
    assert!(matches!(
        members.as_slice(),
        [
            FeatureGeometry::Polygon(_),
            FeatureGeometry::LineString(_),
            FeatureGeometry::MultiPoint(_)
        ]
    ));
}

#[test]
fn a_windows_cyrillic_tab_decodes_its_values() {
    let layer = read_mapinfo(&fixture("cyrillic.tab")).unwrap();

    assert_eq!(layer.ogr_geometry_type, "Point");
    assert_eq!(names(&layer), ["Москва"]);
}

fn copy_fixture(directory: &Path, name: &str, renamed: &str, extensions: &[&str]) -> PathBuf {
    for extension in extensions {
        std::fs::copy(
            fixture(&format!("{name}.{extension}")),
            directory.join(format!("{renamed}.{}", extension.to_ascii_uppercase())),
        )
        .unwrap();
    }
    directory.join(format!("{renamed}.TAB"))
}

#[test]
fn upper_case_extensions_find_their_siblings() {
    let directory = tempfile::tempdir().unwrap();
    let path = copy_fixture(
        directory.path(),
        "objects",
        "OBJECTS",
        &["tab", "dat", "map", "id"],
    );

    let layer = read_mapinfo(&path).unwrap();

    assert_eq!(layer.collection.features.len(), 9);
    assert!(layer.collection.features[0].geometry.is_some());
}

#[test]
fn a_tab_without_its_map_reads_every_record_without_geometry() {
    let directory = tempfile::tempdir().unwrap();
    let path = copy_fixture(directory.path(), "objects", "objects", &["tab", "dat"]);

    let layer = read_mapinfo(&path).unwrap();

    assert_eq!(layer.ogr_geometry_type, "None");
    assert!(layer.crs.is_none() && layer.extent.is_none());
    assert_eq!(layer.collection.features.len(), 9);
    assert!(
        layer
            .collection
            .features
            .iter()
            .all(|feature| feature.geometry.is_none())
    );
}

#[test]
fn a_truncated_map_raises_an_error_naming_the_file_and_offset() {
    let directory = tempfile::tempdir().unwrap();
    let path = copy_fixture(
        directory.path(),
        "objects",
        "objects",
        &["tab", "dat", "map", "id"],
    );
    let map = directory.path().join("objects.MAP");
    let bytes = std::fs::read(&map).unwrap();
    std::fs::write(&map, &bytes[..1024]).unwrap();

    let error = read_mapinfo(&path).err().unwrap().to_string();

    assert!(
        error.contains("objects.MAP") && error.contains("offset"),
        "{error}"
    );
}

#[test]
fn tables_other_than_native_ones_are_refused_naming_their_kind() {
    let directory = tempfile::tempdir().unwrap();
    let kinds = [
        (
            "view",
            "!table\n!version 300\n\nOpen Table \"a\" Hide\ncreate view joined As Select * From a\n",
        ),
        (
            "seamless",
            "!table\n!version 300\n\nDefinition Table\n  Fields 1\n    Table Char (100) ;\nbegin_metadata\n\"\\IsSeamless\" = \"TRUE\"\nend_metadata\n",
        ),
        (
            "RASTER",
            "!table\n!version 300\n\nDefinition Table\n  File \"image.tif\"\n  Type \"RASTER\"\n",
        ),
        (
            "dbf",
            "!table\n!version 300\n\nDefinition Table\n  Type DBF\n  Fields 1\n    name Char (10) ;\n",
        ),
    ];
    for (kind, tab) in kinds {
        let path = directory.path().join(format!("{kind}.tab"));
        std::fs::write(&path, tab).unwrap();

        let error = read_mapinfo(&path).err().unwrap().to_string();

        assert!(error.contains(kind), "{error}");
    }
}

#[test]
fn feature_ids_are_record_numbers_from_1() {
    let ids = |path: &Path| -> Vec<Option<FeatureId>> {
        let layer = read_mapinfo(path).unwrap();
        layer
            .collection
            .features
            .iter()
            .map(|f| f.id.clone())
            .collect()
    };
    // objects.tab has a deleted record 9
    assert_eq!(
        ids(&fixture("objects.tab")),
        [1, 2, 3, 4, 5, 6, 7, 8, 10].map(|id| Some(FeatureId::from(id)))
    );

    let directory = tempfile::tempdir().unwrap();
    let mif = b"Version 300\nColumns 1\n  name Char(20)\nData\nNONE\nPoint 1 2\n";
    let path = write_mif(directory.path(), "pair", mif, None);
    assert_eq!(ids(&path), [1, 2].map(|id| Some(FeatureId::from(id))));
}
