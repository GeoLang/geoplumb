use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::extract::{Query, State};
use axum::routing::get;
use geoplumb::elements::{read_esrijson, read_esrijson_url};
use serde_json::{Value, json};
use topoi_core::geojson::{FeatureGeometry, FeatureId};

#[test]
fn a_feature_set_reads_typed_fields_and_nests_a_hole_wound_like_its_shell() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("parcels.json");
    let response = json!({
        "geometryType": "esriGeometryPolygon",
        "spatialReference": { "wkid": 102100, "latestWkid": 3857 },
        "fields": [
            { "name": "OBJECTID", "type": "esriFieldTypeOID" },
            { "name": "code", "type": "esriFieldTypeSmallInteger" },
            { "name": "height", "type": "esriFieldTypeDouble" },
            { "name": "built", "type": "esriFieldTypeDate" },
            { "name": "site", "type": "esriFieldTypeGlobalID" },
            { "name": "note", "type": "esriFieldTypeXML" }
        ],
        "features": [{
            "attributes": {
                "OBJECTID": 1, "CODE": 7, "height": null, "built": 1_700_000_000_123_i64,
                "site": "{5B3C1F2E-0000-4000-8000-000000000001}", "note": "x"
            },
            "geometry": { "rings": [
                [[0, 0], [0, 10], [10, 10], [10, 0], [0, 0]],
                [[2, 2], [2, 4], [4, 4], [4, 2], [2, 2]]
            ] }
        }]
    });
    std::fs::write(&path, response.to_string()).unwrap();

    let layer = read_esrijson(&path).unwrap();

    assert_eq!(layer.crs.unwrap().epsg(), Some(3857));
    assert_eq!(layer.ogr_geometry_type, "Polygon");
    let types: Vec<(&str, &str)> = layer
        .ogr_field_types
        .iter()
        .map(|(name, kind)| (name.as_str(), *kind))
        .collect();
    assert_eq!(
        types,
        [
            ("OBJECTID", "Integer"),
            ("code", "Integer(Int16)"),
            ("height", "Real"),
            ("built", "DateTime"),
            ("site", "String(UUID)"),
            ("note", "String"),
        ]
    );
    let [feature] = layer.collection.features.as_slice() else {
        panic!("one feature");
    };
    assert_eq!(feature.properties["code"], json!(7));
    assert_eq!(feature.properties["height"], Value::Null);
    assert_eq!(
        feature.properties["built"],
        json!("2023-11-14T22:13:20.123Z")
    );
    let Some(FeatureGeometry::Polygon(polygon)) = &feature.geometry else {
        panic!("a polygon, got {:?}", feature.geometry);
    };
    assert_eq!(polygon.interiors().len(), 1);
}

#[test]
fn a_feature_set_without_fields_guesses_them_from_the_attributes_as_gdal_does() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("guessed.json");
    // gdal adds no ordering edge that closes a cycle, so the second feature's c before b is dropped
    let response = json!({
        "geometryType": "esriGeometryPoint",
        "spatialReference": { "wkid": 4326 },
        "features": [
            { "attributes": { "b": 1, "a": "x", "info": { "p": 1 }, "tags": ["s"], "late": null },
              "geometry": { "x": 1, "y": 2 } },
            { "attributes": { "a": "y", "c": true, "b": 3_000_000_000_i64, "tags": [1, "t"], "late": 2.5 },
              "geometry": { "x": 3, "y": 4 } }
        ]
    });
    std::fs::write(&path, response.to_string()).unwrap();

    let layer = read_esrijson(&path).unwrap();

    let types: Vec<(&str, &str)> = layer
        .ogr_field_types
        .iter()
        .map(|(name, kind)| (name.as_str(), *kind))
        .collect();
    assert_eq!(
        types,
        [
            ("b", "Integer64"),
            ("a", "String"),
            ("c", "Integer(Boolean)"),
            ("info.p", "Integer"),
            ("tags", "String(JSON)"),
            ("late", "Real"),
        ]
    );
    let [first, second] = layer.collection.features.as_slice() else {
        panic!("two features");
    };
    assert_eq!(second.properties["c"], json!(true));
    assert_eq!(second.properties["b"], json!(3_000_000_000_i64));
    // gdal keeps a json field's value as json-c writes it, and finds no top level attribute for a flattened field
    assert_eq!(second.properties["tags"], json!("[ 1, \"t\" ]"));
    assert_eq!(first.properties["info.p"], Value::Null);
}

#[test]
fn a_deprecated_wkid_reads_as_its_one_replacement_as_gdal_reads_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("deprecated.json");
    // proj.db's deprecation table names EPSG:3857 the one replacement of EPSG:3785
    let response = json!({
        "geometryType": "esriGeometryPoint",
        "spatialReference": { "wkid": 3785 },
        "fields": [{ "name": "OBJECTID", "type": "esriFieldTypeOID" }],
        "features": [{ "attributes": { "OBJECTID": 1 }, "geometry": { "x": 1000, "y": 2000 } }]
    });
    std::fs::write(&path, response.to_string()).unwrap();

    let layer = read_esrijson(&path).unwrap();

    assert_eq!(layer.crs.unwrap().epsg(), Some(3857));
}

const FEATURE_COUNT: usize = 5;
const SERVER_PAGE_LIMIT: usize = 2;

type RequestLog = Arc<Mutex<Vec<HashMap<String, String>>>>;

async fn query(
    State(requests): State<RequestLog>,
    Query(parameters): Query<HashMap<String, String>>,
) -> String {
    requests.lock().unwrap().push(parameters.clone());
    let number = |key: &str, default: usize| {
        parameters
            .get(key)
            .map_or(default, |value| value.parse().unwrap())
    };
    let offset = number("resultOffset", 0);
    let count = number("resultRecordCount", SERVER_PAGE_LIMIT).min(SERVER_PAGE_LIMIT);
    let end = (offset + count).min(FEATURE_COUNT);
    let features: Vec<Value> = (offset..end)
        .map(|index| json!({ "attributes": { "OBJECTID": index + 1 }, "geometry": { "x": index, "y": 0 } }))
        .collect();
    json!({
        "geometryType": "esriGeometryPoint",
        "spatialReference": { "wkid": 4326 },
        "fields": [{ "name": "OBJECTID", "type": "esriFieldTypeOID" }],
        "features": features,
        "exceededTransferLimit": end < FEATURE_COUNT
    })
    .to_string()
}

#[tokio::test]
async fn a_query_url_pages_on_from_the_first_page_size_while_the_server_exceeds_its_limit() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let app = axum::Router::new()
        .route("/query", get(query))
        .with_state(Arc::clone(&requests));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let url = format!("http://{address}/query?where=1%3D1&outFields=*&f=json");

    let layer = tokio::task::spawn_blocking(move || read_esrijson_url(&url))
        .await
        .unwrap()
        .unwrap();

    let ids: Vec<Value> = layer
        .collection
        .features
        .iter()
        .map(|feature| feature.properties["OBJECTID"].clone())
        .collect();
    assert_eq!(ids, [json!(1), json!(2), json!(3), json!(4), json!(5)]);
    let offsets: Vec<Option<String>> = requests
        .lock()
        .unwrap()
        .iter()
        .map(|parameters| parameters.get("resultOffset").cloned())
        .collect();
    assert_eq!(
        offsets,
        [None, Some("2".to_string()), Some("4".to_string())]
    );
}

#[test]
fn the_object_id_is_the_feature_id() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sites.json");
    let feature =
        |attributes: Value| json!({ "attributes": attributes, "geometry": { "x": 1, "y": 2 } });
    let response = json!({
        "geometryType": "esriGeometryPoint",
        "spatialReference": { "wkid": 4326 },
        "fields": [
            { "name": "site", "type": "esriFieldTypeInteger" },
            { "name": "FID", "type": "esriFieldTypeOID" }
        ],
        "features": [
            feature(json!({ "FID": 30, "site": 1 })),
            feature(json!({ "fid": 4, "site": 2 })),
            feature(json!({ "FID": null, "site": 3 })),
            feature(json!({ "FID": -5, "site": 4 })),
        ]
    });
    std::fs::write(&path, response.to_string()).unwrap();

    let layer = read_esrijson(&path).unwrap();

    let ids: Vec<Option<FeatureId>> = layer
        .collection
        .features
        .iter()
        .map(|f| f.id.clone())
        .collect();
    assert_eq!(ids, [Some(30.into()), Some(4.into()), None, None]);
}
