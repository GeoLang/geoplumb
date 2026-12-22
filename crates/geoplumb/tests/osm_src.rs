use std::collections::HashMap;
use std::path::{Path, PathBuf};

use geoplumb::Bbox;
use geoplumb::elements::{OsmFile, OsmLayer, read_osm};
use serde_json::Value;
use topoi_core::Coord;
use topoi_core::geojson::{Feature, FeatureGeometry, FeatureId};

fn fixture() -> PathBuf {
    // ogr2ogr 3.13.3 reads the values these tests expect from this file
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/osm_fixture/fixture.osm.pbf")
}

fn by_id<'a>(file: &'a OsmFile, layer: OsmLayer, id_field: &str) -> HashMap<String, &'a Feature> {
    file.layer(layer)
        .features
        .iter()
        .filter_map(|feature| match &feature.properties[id_field] {
            Value::String(id) => Some((id.clone(), feature)),
            _ => None,
        })
        .collect()
}

fn coords(points: &[(f64, f64)]) -> Vec<Coord> {
    points.iter().map(|&(x, y)| Coord::new(x, y)).collect()
}

fn main_street() -> Vec<Coord> {
    coords(&[(9.5, 47.11), (9.51, 47.11), (9.52, 47.115)])
}

fn building() -> Vec<Coord> {
    coords(&[
        (9.5, 47.12),
        (9.501, 47.12),
        (9.501, 47.121),
        (9.5, 47.121),
        (9.5, 47.12),
    ])
}

fn polygon_rings(feature: &Feature) -> Vec<Vec<Vec<Coord>>> {
    let Some(FeatureGeometry::MultiPolygon(polygons)) = &feature.geometry else {
        panic!("expected a multipolygon, got {:?}", feature.geometry);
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
fn reads_points_with_a_significant_tag_and_their_other_tags() {
    let file = read_osm(&fixture()).unwrap();
    let points = by_id(&file, OsmLayer::Points, "osm_id");
    assert_eq!(points.len(), 2, "node 2 has only insignificant tags");
    assert_eq!(points["1"].properties["name"], Value::from("Fountain"));
    assert_eq!(
        points["1"].properties["other_tags"],
        Value::from("\"amenity\"=>\"fountain\"")
    );
    assert_eq!(
        points["3"].properties["other_tags"],
        Value::Null,
        "note is an ignored key"
    );
    assert_eq!(
        points["3"].properties.len(),
        OsmLayer::Points.ogr_field_types().len()
    );
    assert_eq!(
        file.extent,
        Some(Bbox::new(9.49, 47.09, 9.600000000000001, 47.2))
    );
}

#[test]
fn reads_ways_that_are_not_areas_as_lines_with_a_z_order() {
    let file = read_osm(&fixture()).unwrap();
    let lines = by_id(&file, OsmLayer::Lines, "osm_id");
    assert_eq!(
        lines.len(),
        2,
        "the building and the untagged ways are not lines"
    );
    let street = &lines["10"].properties;
    assert_eq!(street["highway"], Value::from("primary"));
    assert_eq!(street["z_order"], Value::from(27));
    assert_eq!(
        street["other_tags"],
        Value::from(r#""bridge"=>"yes","layer"=>"1","description"=>"say \"hi\" \\o/""#)
    );
    let Some(FeatureGeometry::LineString(line)) = &lines["10"].geometry else {
        panic!("a line reads as a linestring");
    };
    assert_eq!(line.coords(), main_street());
    assert_eq!(
        lines["12"].properties["other_tags"],
        Value::from(r#""leisure"=>"park","area"=>"no""#),
        "area=no keeps a closed leisure way a line"
    );
}

#[test]
fn builds_multipolygons_from_relations_and_closed_area_ways() {
    let file = read_osm(&fixture()).unwrap();
    let relations = by_id(&file, OsmLayer::Multipolygons, "osm_id");
    let ways = by_id(&file, OsmLayer::Multipolygons, "osm_way_id");
    let mut relation_ids: Vec<_> = relations.keys().map(String::as_str).collect();
    relation_ids.sort();
    assert_eq!(
        relation_ids,
        ["100", "101"],
        "relation 104 has a missing way"
    );
    assert_eq!(
        ways.keys().collect::<Vec<_>>(),
        ["11"],
        "way 33 is relation 101's outer ring"
    );

    let wood = relations["100"];
    assert_eq!(wood.properties["landuse"], Value::from("forest"));
    assert_eq!(
        wood.properties["other_tags"],
        Value::from("\"leaf_type\"=>\"mixed\"")
    );
    let outer = coords(&[
        (9.5, 47.15),
        (9.54, 47.15),
        (9.54, 47.19),
        (9.5, 47.19),
        (9.5, 47.15),
    ]);
    let inner = coords(&[(9.51, 47.16), (9.52, 47.16), (9.515, 47.17), (9.51, 47.16)]);
    assert_eq!(polygon_rings(wood), [vec![outer, inner]]);

    let pond = &relations["101"].properties;
    assert_eq!(pond["name"], Value::from("Pond"));
    assert_eq!(pond["natural"], Value::from("water"));
    assert_eq!(pond["type"], Value::from("multipolygon"));
    assert_eq!(
        pond["other_tags"],
        Value::Null,
        "the way's fixme tag is not stored"
    );

    assert_eq!(ways["11"].properties["building"], Value::from("yes"));
    assert_eq!(ways["11"].properties["osm_id"], Value::Null);
    assert_eq!(polygon_rings(ways["11"]), [vec![building()]]);
}

#[test]
fn reads_routes_as_multilinestrings_and_other_relations_as_collections() {
    let file = read_osm(&fixture()).unwrap();
    let routes = by_id(&file, OsmLayer::Multilinestrings, "osm_id");
    assert_eq!(routes.len(), 1);
    assert_eq!(
        routes["102"].properties["other_tags"],
        Value::from("\"route\"=>\"bus\"")
    );
    let Some(FeatureGeometry::MultiLineString(route)) = &routes["102"].geometry else {
        panic!("a route reads as a multilinestring");
    };
    assert_eq!(route.linestrings().len(), 1, "the stop node is left out");
    assert_eq!(route.linestrings()[0].coords(), main_street());

    let others = by_id(&file, OsmLayer::OtherRelations, "osm_id");
    assert_eq!(others.len(), 1);
    let Some(FeatureGeometry::GeometryCollection(members)) = &others["103"].geometry else {
        panic!("a site reads as a geometry collection");
    };
    let [
        FeatureGeometry::Point(stop),
        FeatureGeometry::Polygon(area),
        FeatureGeometry::LineString(street),
    ] = members.as_slice()
    else {
        panic!("the site's node, area way and way are its members, got {members:?}");
    };
    assert_eq!(stop.0, Coord::new(9.5, 47.1));
    assert_eq!(area.exterior().coords(), building());
    assert_eq!(street.coords(), main_street());
}

#[test]
fn the_osm_id_is_the_feature_id() {
    let file = read_osm(&fixture()).unwrap();
    let ids = |layer| -> Vec<Option<FeatureId>> {
        let features = &file.layer(layer).features;
        features.iter().map(|feature| feature.id.clone()).collect()
    };
    assert_eq!(
        ids(OsmLayer::Points),
        [1, 3].map(|id| Some(FeatureId::from(id)))
    );
    assert_eq!(
        ids(OsmLayer::Lines),
        [10, 12].map(|id| Some(FeatureId::from(id)))
    );
    assert_eq!(
        ids(OsmLayer::Multipolygons),
        [100, 101, 11].map(|id| Some(FeatureId::from(id)))
    );
}
