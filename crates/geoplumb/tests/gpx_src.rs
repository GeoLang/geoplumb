use std::path::{Path, PathBuf};

use geoplumb::elements::{GPX_LAYERS, OgrLayer, VecSrc, read_gpx_layer};
use serde_json::{Value, json};
use topoi_core::geojson::{FeatureGeometry, FeatureId};
use topoi_core::{Coord, LineString, MultiLineString, Point};

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/gpx_fixture/fixture.gpx")
}

fn layer(name: &str) -> OgrLayer {
    read_gpx_layer(&fixture(), name).unwrap()
}

fn value<'a>(layer: &'a OgrLayer, feature: usize, field: &str) -> &'a Value {
    &layer.collection.features[feature].properties[field]
}

#[test]
fn waypoints_read_as_gdal_reads_them() {
    let waypoints = layer("waypoints");
    // gdal's GPX driver skips a waypoint without a latitude
    assert_eq!(waypoints.collection.features.len(), 2);
    assert_eq!(
        waypoints.collection.features[0].geometry,
        Some(FeatureGeometry::Point(Point::new(7.25, 46.5)))
    );
    assert_eq!(value(&waypoints, 0, "ele"), &json!(1200.5));
    assert_eq!(value(&waypoints, 0, "time"), &json!("2020-01-02T03:04:05Z"));
    assert_eq!(value(&waypoints, 0, "name"), &json!("Peak & hut"));
    assert_eq!(value(&waypoints, 0, "link1_href"), &json!("http://a"));
    assert_eq!(value(&waypoints, 0, "link1_type"), &json!("text/html"));
    assert_eq!(value(&waypoints, 0, "link2_href"), &json!("http://b"));
    assert_eq!(value(&waypoints, 0, "link2_text"), &Value::Null);
    assert_eq!(value(&waypoints, 0, "sat"), &json!(7));
    assert_eq!(value(&waypoints, 0, "color"), &json!("red"));
    assert_eq!(value(&waypoints, 1, "gpxtpx_depth"), &json!(3.0));
    let types: Vec<(&str, &str)> = waypoints
        .ogr_field_types
        .iter()
        .map(|(name, kind)| (name.as_str(), *kind))
        .collect();
    assert_eq!(types[..2], [("ele", "Real"), ("time", "DateTime")]);
    assert_eq!(
        types[types.len() - 3..],
        [
            ("dgpsid", "Integer"),
            ("color", "String"),
            ("gpxtpx_depth", "Real")
        ]
    );
}

#[test]
fn routes_and_tracks_read_as_lines() {
    let routes = layer("routes");
    assert_eq!(routes.ogr_geometry_type, "LineString");
    assert_eq!(
        routes.collection.features[0].geometry,
        Some(FeatureGeometry::LineString(LineString::new(vec![
            Coord::new(2.0, 1.0),
            Coord::new(4.0, 3.0)
        ])))
    );
    assert_eq!(value(&routes, 0, "number"), &json!(4));
    let tracks = layer("tracks");
    assert_eq!(tracks.collection.features.len(), 2);
    assert_eq!(
        tracks.collection.features[0].geometry,
        Some(FeatureGeometry::MultiLineString(MultiLineString::new(
            vec![
                LineString::new(vec![Coord::new(7.0, 46.0), Coord::new(7.1, 46.1)]),
                LineString::new(vec![Coord::new(7.2, 46.2)]),
            ]
        )))
    );
    assert_eq!(tracks.collection.features[1].geometry, None);
}

#[test]
fn track_points_carry_their_ids_and_extension_markup() {
    let points = layer("track_points");
    let ids = |feature: usize| {
        ["track_fid", "track_seg_id", "track_seg_point_id"]
            .map(|field| value(&points, feature, field).clone())
    };
    assert_eq!(ids(0), [json!(0), json!(0), json!(0)]);
    assert_eq!(ids(1), [json!(0), json!(0), json!(1)]);
    // the empty segment counts, as gdal counts it
    assert_eq!(ids(2), [json!(0), json!(2), json!(0)]);
    assert_eq!(value(&points, 0, "time"), &json!("2020-01-02T03:04:05"));
    assert_eq!(
        value(&points, 0, "gpxtpx_TrackPointExtension"),
        &json!(
            "            <gpxtpx:hr>140</gpxtpx:hr>            <gpxtpx:cad unit=\"rpm\" >80</gpxtpx:cad>          "
        )
    );
    let route_points = layer("route_points");
    assert_eq!(
        value(&route_points, 1, "time"),
        &json!("2020-01-02T03:04:05.250+02:00")
    );
    assert_eq!(value(&route_points, 1, "route_point_id"), &json!(1));
}

#[test]
fn the_source_serves_a_layer_and_refuses_an_unknown_one() {
    let source = VecSrc::from_gpx(&fixture(), "track_points");
    assert!(source.is_ok());
    let error = read_gpx_layer(&fixture(), "trackpoints")
        .err()
        .unwrap()
        .to_string();
    assert!(error.contains(&GPX_LAYERS.join(", ")), "{error}");
}

#[test]
fn a_waypoint_without_a_position_takes_a_number() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("adrift.gpx");
    std::fs::write(
        &path,
        r#"<gpx version="1.1" creator="t" xmlns="http://www.topografix.com/GPX/1/1">
        <wpt><name>adrift</name></wpt><wpt lat="46" lon="7"/><wpt lat="46"/><wpt lat="46" lon="8"/></gpx>"#,
    )
    .unwrap();
    let waypoints = read_gpx_layer(&path, "waypoints").unwrap();
    let ids: Vec<Option<FeatureId>> = waypoints
        .collection
        .features
        .iter()
        .map(|f| f.id.clone())
        .collect();
    assert_eq!(ids, [1, 3].map(|id| Some(FeatureId::from(id))));
}
