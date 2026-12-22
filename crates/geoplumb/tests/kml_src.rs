use std::collections::HashMap;
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};

use geoplumb::VectorFeature;
use geoplumb::elements::vector::OgrFieldType;
use geoplumb::elements::{KmlLayer, VecSrc, read_kml, write_kml};
use serde_json::{Value, json};
use topoi_core::geojson::{Feature, FeatureGeometry, FeatureId};
use topoi_core::{Coord, LineString, MultiPoint, MultiPolygon, Point, Polygon, Ring};

const NESTED: &str = r##"<?xml version="1.0" encoding="UTF-8"?>
<kml xmlns="http://www.opengis.net/kml/2.2">
<Document><name>doc</name>
<Schema name="s" id="S">
  <SimpleField name="pop" type="int"/>
  <SimpleField name="ratio" type="double"/>
  <SimpleField name="flag" type="bool"/>
  <SimpleField name="label" type="string"/>
  <SimpleField name="id" type="string"/>
</Schema>
<Placemark><name>top</name><Point><coordinates>1,2</coordinates></Point></Placemark>
<Folder><name> outer
</name>
  <Placemark><name>a &amp; <![CDATA[<b>b</b>]]></name><description>desc a</description>
    <ExtendedData><SchemaData schemaUrl="#s">
      <SimpleData name="pop">
  5 </SimpleData><SimpleData name="ratio">0.5</SimpleData><SimpleData name="flag">TRUE</SimpleData>
      <SimpleData name="id">x</SimpleData>
    </SchemaData></ExtendedData>
    <Point><coordinates>1,2,3</coordinates></Point></Placemark>
  <Folder><name>inner</name>
    <Placemark><name>b</name>
      <ExtendedData><Data name="free text"><value> x </value></Data></ExtendedData>
      <LineString><coordinates>0,0 1, 1
        2,2</coordinates></LineString></Placemark>
    <Folder><name>deep</name>
      <Placemark><name>c</name><MultiGeometry><Point><coordinates>0,0</coordinates></Point><LineString><coordinates>0,0 1,1</coordinates></LineString></MultiGeometry></Placemark>
    </Folder>
  </Folder>
  <Placemark><name>d</name><Polygon>
    <outerBoundaryIs><LinearRing><coordinates>0,0 4,0 4,4 0,4 0,0</coordinates></LinearRing></outerBoundaryIs>
    <innerBoundaryIs><LinearRing><coordinates>1,1 2,1 2,2 1,1</coordinates></LinearRing></innerBoundaryIs>
  </Polygon></Placemark>
</Folder>
<Folder><name>empty</name></Folder>
<Folder>
  <Placemark><name>e</name><MultiGeometry>
    <Polygon><outerBoundaryIs><LinearRing><coordinates>0,0 1,0 1,1 0,0</coordinates></LinearRing></outerBoundaryIs></Polygon>
    <Polygon><outerBoundaryIs><LinearRing><coordinates>5,5 6,5 6,6 5,5</coordinates></LinearRing></outerBoundaryIs></Polygon>
  </MultiGeometry></Placemark>
  <Placemark><name>f</name><MultiGeometry><Point><coordinates>0,0</coordinates></Point><Point><coordinates>1,1</coordinates></Point></MultiGeometry></Placemark>
  <Placemark><name>g</name></Placemark>
</Folder>
<Folder><name>Inner</name></Folder>
</Document></kml>
"##;

fn write_file(dir: &Path, name: &str, contents: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, contents).unwrap();
    path
}

fn read_layers(path: &Path) -> Vec<KmlLayer> {
    let file = read_kml(path).unwrap();
    file.layer_names()
        .iter()
        .map(|name| file.read_layer(name).unwrap())
        .collect()
}

fn layer<'a>(layers: &'a [KmlLayer], name: &str) -> &'a KmlLayer {
    layers.iter().find(|layer| layer.name == name).unwrap()
}

fn feature_named<'a>(layer: &'a KmlLayer, name: &str) -> &'a Feature {
    layer
        .features
        .features
        .iter()
        .find(|feature| feature.properties["Name"] == json!(name))
        .unwrap()
}

fn coords(pairs: &[(f64, f64)]) -> Vec<Coord> {
    pairs.iter().map(|&(x, y)| Coord::new(x, y)).collect()
}

#[test]
fn every_folder_is_a_layer_named_as_gdal_names_it() {
    let dir = tempfile::tempdir().unwrap();
    let layers = read_layers(&write_file(dir.path(), "nested.kml", NESTED));
    let names: Vec<&str> = layers.iter().map(|layer| layer.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "doc",
            "outer",
            "inner",
            "deep",
            "empty",
            "Layer3",
            "Inner (#2)"
        ]
    );
    let counts: Vec<usize> = layers
        .iter()
        .map(|layer| layer.features.features.len())
        .collect();
    assert_eq!(counts, [1, 2, 1, 1, 0, 3, 0]);
}

#[test]
fn schema_fields_take_their_type_and_reserved_names_get_a_number() {
    let dir = tempfile::tempdir().unwrap();
    let layers = read_layers(&write_file(dir.path(), "nested.kml", NESTED));
    let outer = layer(&layers, "outer");
    assert_eq!(
        outer.fields,
        [
            ("Name".to_string(), OgrFieldType::String),
            ("description".to_string(), OgrFieldType::String),
            ("pop".to_string(), OgrFieldType::Integer),
            ("ratio".to_string(), OgrFieldType::Real),
            ("flag".to_string(), OgrFieldType::Boolean),
            ("label".to_string(), OgrFieldType::String),
            ("id2".to_string(), OgrFieldType::String),
        ]
    );
    let a = feature_named(outer, "a & <b>b</b>");
    assert_eq!(a.properties["description"], json!("desc a"));
    assert_eq!(a.properties["pop"], json!(5));
    assert_eq!(a.properties["ratio"], json!(0.5));
    assert_eq!(a.properties["flag"], json!(true));
    assert_eq!(a.properties["label"], Value::Null);
    assert_eq!(a.properties["id2"], json!("x"));
    assert_eq!(
        a.geometry,
        Some(FeatureGeometry::Point(Point::new(1.0, 2.0)))
    );

    let d = feature_named(outer, "d");
    assert_eq!(d.properties["description"], Value::Null);
    assert_eq!(
        d.geometry,
        Some(FeatureGeometry::Polygon(Polygon::new(
            Ring::new(coords(&[
                (0.0, 0.0),
                (4.0, 0.0),
                (4.0, 4.0),
                (0.0, 4.0),
                (0.0, 0.0)
            ])),
            vec![Ring::new(coords(&[
                (1.0, 1.0),
                (2.0, 1.0),
                (2.0, 2.0),
                (1.0, 1.0)
            ]))],
        )))
    );
}

#[test]
fn untyped_data_reads_as_laundered_text_fields() {
    let dir = tempfile::tempdir().unwrap();
    let layers = read_layers(&write_file(dir.path(), "nested.kml", NESTED));
    let inner = layer(&layers, "inner");
    assert_eq!(
        inner.fields.last().unwrap(),
        &("free_text".to_string(), OgrFieldType::String)
    );
    let b = feature_named(inner, "b");
    assert_eq!(b.properties["free_text"], json!(" x "));
    assert_eq!(
        b.geometry,
        Some(FeatureGeometry::LineString(LineString::new(coords(&[
            (0.0, 0.0),
            (1.0, 1.0),
            (2.0, 2.0)
        ]))))
    );
}

#[test]
fn a_multigeometry_reads_as_the_multi_type_its_members_share() {
    let dir = tempfile::tempdir().unwrap();
    let layers = read_layers(&write_file(dir.path(), "nested.kml", NESTED));
    let mixed = feature_named(layer(&layers, "deep"), "c");
    assert_eq!(
        mixed.geometry,
        Some(FeatureGeometry::GeometryCollection(vec![
            FeatureGeometry::Point(Point::new(0.0, 0.0)),
            FeatureGeometry::LineString(LineString::new(coords(&[(0.0, 0.0), (1.0, 1.0)]))),
        ]))
    );
    let polys = layer(&layers, "Layer3");
    assert!(matches!(
        &feature_named(polys, "e").geometry,
        Some(FeatureGeometry::MultiPolygon(polygons)) if polygons.polygons().len() == 2
    ));
    assert_eq!(
        feature_named(polys, "f").geometry,
        Some(FeatureGeometry::MultiPoint(MultiPoint::new(vec![
            Point::new(0.0, 0.0),
            Point::new(1.0, 1.0)
        ])))
    );
    assert_eq!(feature_named(polys, "g").geometry, None);
}

#[test]
fn a_kmz_reads_its_first_kml_entry() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("nested.kmz");
    let mut archive = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
    archive
        .start_file("files/readme.txt", zip::write::SimpleFileOptions::default())
        .unwrap();
    archive.write_all(b"not a kml").unwrap();
    archive
        .start_file("doc.kml", zip::write::SimpleFileOptions::default())
        .unwrap();
    archive.write_all(NESTED.as_bytes()).unwrap();
    archive.finish().unwrap();
    let from_kmz = read_layers(&path);
    let from_kml = read_layers(&write_file(dir.path(), "nested.kml", NESTED));
    assert_eq!(from_kmz.len(), from_kml.len());
    for (zipped, plain) in from_kmz.iter().zip(&from_kml) {
        assert_eq!(zipped.name, plain.name);
        assert_eq!(zipped.fields, plain.fields);
        assert_eq!(
            zipped.features.features.len(),
            plain.features.features.len()
        );
    }
}

#[test]
fn a_placemark_at_the_root_is_a_layer_named_after_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_file(
        dir.path(),
        "lone.kml",
        r#"<kml><Placemark><name>p</name><Point><coordinates>3,4</coordinates></Point></Placemark></kml>"#,
    );
    let layers = read_layers(&path);
    assert_eq!(layers.len(), 1);
    assert_eq!(layers[0].name, "lone");
    assert_eq!(layers[0].features.features.len(), 1);
}

#[test]
fn a_value_its_field_type_cannot_hold_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_file(
        dir.path(),
        "bad.kml",
        &NESTED.replace(
            "<SimpleData name=\"ratio\">0.5",
            "<SimpleData name=\"ratio\">half",
        ),
    );
    let error = read_kml(&path)
        .unwrap()
        .read_layer("outer")
        .err()
        .unwrap()
        .to_string();
    assert!(error.contains("layer outer, placemark 1"), "{error}");
    assert!(error.contains("\"half\""), "{error}");
}

#[test]
fn a_truncated_file_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let cut = NESTED.find("<Folder><name>deep").unwrap();
    let path = write_file(dir.path(), "cut.kml", &NESTED[..cut]);
    let error = read_kml(&path).err().unwrap().to_string();
    assert!(error.contains("the file ends inside"), "{error}");
}

#[test]
fn the_source_serves_the_layer_it_names_and_lists_them_for_a_wrong_name() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_file(dir.path(), "nested.kml", NESTED);
    assert!(VecSrc::from_kml(&path, Some("inner")).is_ok());
    assert!(VecSrc::from_kml(&path, None).is_ok());
    let missing = VecSrc::from_kml(&path, Some("nowhere"))
        .err()
        .unwrap()
        .to_string();
    assert!(missing.contains("doc, outer, inner"), "{missing}");
    let empty = VecSrc::from_kml(&path, Some("empty"))
        .err()
        .unwrap()
        .to_string();
    assert!(empty.contains("no placemark with a geometry"), "{empty}");
}

fn feature(id: u64, geometry: FeatureGeometry, properties: Value) -> VectorFeature {
    let Value::Object(properties) = properties else {
        panic!("properties are an object");
    };
    VectorFeature {
        id,
        geometry,
        properties: properties.into_iter().collect::<HashMap<_, _>>(),
    }
}

#[test]
fn a_written_layer_reads_back_with_the_types_gdal_gives_it() {
    let features = vec![
        feature(
            0,
            FeatureGeometry::Polygon(Polygon::new(
                Ring::new(coords(&[(0.0, 0.0), (4.0, 0.0), (4.0, 4.0), (0.0, 0.0)])),
                vec![Ring::new(coords(&[
                    (1.0, 0.5),
                    (2.0, 0.5),
                    (2.0, 1.5),
                    (1.0, 0.5),
                ]))],
            )),
            json!({
                "NAME": "  <first> & co",
                "Description": "one",
                "count": 7,
                "big": 9_000_000_000_i64,
                "share": 0.1,
                "open": true,
                "note": null,
            }),
        ),
        feature(
            1,
            FeatureGeometry::MultiPolygon(MultiPolygon::new(vec![
                Polygon::new(
                    Ring::new(coords(&[
                        (10.0, 10.0),
                        (11.0, 10.0),
                        (11.0, 11.0),
                        (10.0, 10.0),
                    ])),
                    vec![],
                ),
                Polygon::new(
                    Ring::new(coords(&[
                        (-179.5, -89.5),
                        (179.5, -89.5),
                        (179.5, 89.5),
                        (-179.5, -89.5),
                    ])),
                    vec![],
                ),
            ])),
            json!({"NAME": "second", "count": 2.5, "open": false}),
        ),
        feature(
            2,
            FeatureGeometry::GeometryCollection(vec![
                FeatureGeometry::Point(Point::new(1.0 / 3.0, -45.0)),
                FeatureGeometry::LineString(LineString::new(coords(&[(1.0, 2.0), (3.0, 4.0)]))),
            ]),
            json!({"NAME": "third", "note": "text"}),
        ),
    ];
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("out.kml");
    write_kml(std::fs::File::create(&path).unwrap(), "my layer", &features).unwrap();

    let layers = read_layers(&path);
    assert_eq!(layers.len(), 1);
    let written = &layers[0];
    assert_eq!(written.name, "my_layer");
    // the KML driver writes booleans as int and Integer64 as string
    assert_eq!(
        written.fields,
        [
            ("Name".to_string(), OgrFieldType::String),
            ("description".to_string(), OgrFieldType::String),
            ("big".to_string(), OgrFieldType::String),
            ("count".to_string(), OgrFieldType::Real),
            ("note".to_string(), OgrFieldType::String),
            ("open".to_string(), OgrFieldType::Integer),
            ("share".to_string(), OgrFieldType::Real),
        ]
    );
    let first = feature_named(written, "<first> & co");
    assert_eq!(first.properties["description"], json!("one"));
    assert_eq!(first.properties["count"], json!(7.0));
    assert_eq!(first.properties["big"], json!("9000000000"));
    assert_eq!(first.properties["share"], json!(0.1));
    assert_eq!(first.properties["open"], json!(1));
    assert_eq!(first.properties["note"], Value::Null);
    assert_eq!(first.geometry.as_ref(), Some(&features[0].geometry));

    let second = feature_named(written, "second");
    assert_eq!(second.properties["count"], json!(2.5));
    assert_eq!(second.properties["open"], json!(0));
    assert_eq!(second.properties["description"], Value::Null);
    assert_eq!(second.geometry.as_ref(), Some(&features[1].geometry));

    let third = feature_named(written, "third");
    assert_eq!(third.properties["note"], json!("text"));
    assert_eq!(third.geometry.as_ref(), Some(&features[2].geometry));
}

#[test]
fn a_coordinate_off_the_globe_or_two_name_properties_fail_the_write() {
    let off_globe = [feature(
        0,
        FeatureGeometry::Point(Point::new(500_000.0, 4_000_000.0)),
        json!({}),
    )];
    let error = write_kml(Vec::new(), "utm", &off_globe)
        .err()
        .unwrap()
        .to_string();
    assert!(error.contains("not a longitude and latitude"), "{error}");

    let two_names = [feature(
        0,
        FeatureGeometry::Point(Point::new(1.0, 2.0)),
        json!({"name": "a", "NAME": "b"}),
    )];
    let error = write_kml(Vec::new(), "points", &two_names)
        .err()
        .unwrap()
        .to_string();
    assert!(error.contains("NAME and name"), "{error}");
}

#[test]
fn a_bad_placemark_fails_only_its_own_layer() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_file(
        dir.path(),
        "bad.kml",
        &NESTED.replace(
            "<SimpleData name=\"ratio\">0.5",
            "<SimpleData name=\"ratio\">half",
        ),
    );
    let file = read_kml(&path).unwrap();
    assert_eq!(file.read_layer("inner").unwrap().features.features.len(), 1);
    assert!(VecSrc::from_kml(&path, Some("inner")).is_ok());
    assert!(file.read_layer("outer").is_err());
}

fn zip_bytes(entries: &[(&str, &str)]) -> Vec<u8> {
    let mut archive = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for (name, contents) in entries {
        archive
            .start_file(*name, zip::write::SimpleFileOptions::default())
            .unwrap();
        archive.write_all(contents.as_bytes()).unwrap();
    }
    archive.finish().unwrap().into_inner()
}

#[test]
fn a_kmz_of_network_links_names_the_files_it_links() {
    // ogr2ogr -f LIBKML out.kmz writes this doc.kml and a layers/<name>.kml per layer
    let doc = r#"<?xml version="1.0" encoding="UTF-8"?>
<kml xmlns="http://www.opengis.net/kml/2.2">
  <Document id="root_doc">
    <NetworkLink><name>in</name><Link><href>layers/in.kml</href></Link></NetworkLink>
  </Document>
</kml>"#;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("out.kmz");
    std::fs::write(
        &path,
        zip_bytes(&[("doc.kml", doc), ("layers/in.kml", NESTED)]),
    )
    .unwrap();
    let error = read_kml(&path).err().unwrap().to_string();
    assert!(error.contains("network links to layers/in.kml"), "{error}");
}

#[test]
fn a_kmz_entry_declared_larger_than_the_cap_is_refused() {
    let mut bytes = zip_bytes(&[("doc.kml", NESTED)]);
    let declared = (300_u32 << 20).to_le_bytes();
    // zip stores the uncompressed size 22 bytes into the local header and 24 into the central directory header
    for (signature, offset) in [(b"PK\x03\x04", 22), (b"PK\x01\x02", 24)] {
        let start = bytes
            .windows(4)
            .position(|window| window == signature)
            .unwrap();
        bytes[start + offset..start + offset + 4].copy_from_slice(&declared);
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bomb.kmz");
    std::fs::write(&path, bytes).unwrap();
    let error = read_kml(&path).err().unwrap().to_string();
    assert!(error.contains("doc.kml inflates to more than"), "{error}");
}

#[test]
fn elements_nested_too_deep_are_refused() {
    let depth = 500_000;
    let kml = format!(
        "<kml>{}{}</kml>",
        "<Folder>".repeat(depth),
        "</Folder>".repeat(depth)
    );
    let dir = tempfile::tempdir().unwrap();
    let error = read_kml(&write_file(dir.path(), "deep.kml", &kml))
        .err()
        .unwrap()
        .to_string();
    assert!(error.contains("nest more than 256 levels"), "{error}");
}

#[test]
fn control_characters_are_dropped_from_written_text() {
    let features = [feature(
        0,
        FeatureGeometry::Point(Point::new(1.0, 2.0)),
        json!({"name": "a\u{1}b", "description": "c\u{1f}d", "no\u{2}te": "e\u{7}\tf"}),
    )];
    let mut kml = Vec::new();
    write_kml(&mut kml, "points", &features).unwrap();
    assert!(
        !kml.iter()
            .any(|byte| *byte < 0x20 && !matches!(byte, b'\t' | b'\n' | b'\r'))
    );
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("points.kml");
    std::fs::write(&path, kml).unwrap();
    let layers = read_layers(&path);
    let written = feature_named(&layers[0], "ab");
    assert_eq!(written.properties["description"], json!("cd"));
    assert_eq!(written.properties["note"], json!("e\tf"));
}

#[test]
fn a_placemark_id_made_of_the_layer_name_and_a_number_gives_the_feature_id() {
    let dir = tempfile::tempdir().unwrap();
    let placemark = |id: &str, name: &str| {
        format!(
            "<Placemark {id}><name>{name}</name><Point><coordinates>7,46</coordinates></Point></Placemark>"
        )
    };
    let kml = format!(
        r#"<kml xmlns="http://www.opengis.net/kml/2.2"><Document><name>1st pier</name>
        <GroundOverlay><name>chart</name></GroundOverlay>{}{}{}{}<Folder id="_1st_pier.77"><name>shed</name></Folder>{}{}
        </Document></kml>"#,
        placemark("", "plain"),
        placemark(r#"id="_1st_pier.40""#, "numbered"),
        placemark(r#"id="pier.60""#, "other"),
        placemark(r#"id="_1st_pier.12""#, "lower"),
        placemark("", "after the folder"),
        placemark("", "last"),
    );
    let layers = read_layers(&write_file(dir.path(), "pier.kml", &kml));
    let ids: Vec<Option<FeatureId>> = layer(&layers, "1st pier")
        .features
        .features
        .iter()
        .map(|feature| feature.id.clone())
        .collect();
    // ogrinfo 3.13.3 gives these fids, the overlay being 1
    assert_eq!(
        ids,
        [2, 40, 41, 12, 77, 78].map(|id| Some(FeatureId::from(id)))
    );
}
