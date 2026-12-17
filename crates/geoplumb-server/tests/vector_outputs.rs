use std::path::Path;
use std::process::{Command, Output};

use serde_json::{Value, json};

fn geoplumb(arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_geoplumb"))
        .args(arguments)
        .output()
        .unwrap()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn write_layers(dir: &Path) -> String {
    let square = |west: f64, south: f64| {
        json!([[
            [west, south],
            [west, south + 0.1],
            [west + 0.1, south + 0.1],
            [west + 0.1, south],
            [west, south]
        ]])
    };
    let parcel = |name: &str, west: f64, south: f64| {
        json!({
            "type": "Feature",
            "properties": { "name": name, "a long field name": 5 },
            "geometry": { "type": "Polygon", "coordinates": square(west, south) },
        })
    };
    let parcels = json!({
        "type": "FeatureCollection",
        "features": [parcel("west", 8.2, 47.1), parcel("east", 8.5, 47.1)],
    });
    let source = dir.join("parcels-source.geojson");
    std::fs::write(&source, parcels.to_string()).unwrap();
    let path = dir.join("layers.toml");
    let text = format!(
        "[[layer]]\nname = \"parcels\"\nsource = {{ kind = \"geojson\", path = \"{}\" }}\n",
        source.display().to_string().replace('\\', "/")
    );
    std::fs::write(&path, text).unwrap();
    path.display().to_string()
}

const LON_LAT: [&str; 6] = [
    "--bbox",
    "8,47,9,48",
    "--crs",
    "EPSG:4326",
    "--resolution",
    "0.001",
];
const UTM: [&str; 6] = [
    "--bbox",
    "400000,5200000,500000,5300000",
    "--crs",
    "EPSG:32632",
    "--resolution",
    "100",
];

fn run(layers: &str, window: [&str; 6], output: &Path, more: &[&str]) -> Output {
    let mut arguments = vec!["run", layers, "parcels"];
    arguments.extend(window);
    arguments.extend(["-o", output.to_str().unwrap()]);
    arguments.extend(more);
    geoplumb(&arguments)
}

fn info(path: &Path) -> String {
    let output = geoplumb(&["info", path.to_str().unwrap()]);
    assert!(output.status.success(), "{}", stderr(&output));
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn run_replaces_a_shapefile_with_its_side_files_and_stale_spatial_indexes() {
    let dir = tempfile::tempdir().unwrap();
    let layers = write_layers(dir.path());
    let out = dir.path().join("out");
    std::fs::create_dir(&out).unwrap();
    for name in ["parcels.shp", "parcels.dbf", "parcels.qix", "parcels.sbn"] {
        std::fs::write(out.join(name), "stale").unwrap();
    }
    let output = run(&layers, UTM, &out.join("parcels.shp"), &[]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("property a long field name is field a long fie"),
        "{}",
        stderr(&output)
    );
    let mut names: Vec<String> = std::fs::read_dir(&out)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort_unstable();
    assert_eq!(
        names,
        [
            "parcels.cpg",
            "parcels.dbf",
            "parcels.prj",
            "parcels.shp",
            "parcels.shx"
        ]
    );
    let summary = info(&out.join("parcels.shp"));
    for line in [
        "features: 2",
        "crs: EPSG:32632",
        "- a long fie: Integer",
        "- name: String",
    ] {
        assert!(summary.contains(line), "{line} is not in {summary}");
    }
}

#[test]
fn run_writes_geojson_in_the_output_crs_and_as_rfc7946_on_request() {
    let dir = tempfile::tempdir().unwrap();
    let layers = write_layers(dir.path());
    let out = dir.path().join("parcels.geojson");

    let output = run(&layers, UTM, &out, &[]);
    assert!(output.status.success(), "{}", stderr(&output));
    let collection: Value = serde_json::from_slice(&std::fs::read(&out).unwrap()).unwrap();
    assert_eq!(
        collection["crs"]["properties"]["name"],
        "urn:ogc:def:crs:EPSG::32632"
    );
    let easting = &collection["features"][0]["geometry"]["coordinates"][0][0][0];
    assert!(easting.as_f64().unwrap() > 400_000.0, "{easting}");
    assert!(info(&out).contains("crs: EPSG:32632"));

    let output = run(&layers, LON_LAT, &out, &["--rfc7946"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let collection: Value = serde_json::from_slice(&std::fs::read(&out).unwrap()).unwrap();
    assert_eq!(collection.get("crs"), None);
    assert!(info(&out).contains("crs: EPSG:4326"));

    for (window, name, problem) in [
        (UTM, "refused.geojson", "--crs EPSG:4326"),
        (LON_LAT, "refused.shp", "--rfc7946 applies to a .geojson"),
    ] {
        let refused = dir.path().join(name);
        let output = run(&layers, window, &refused, &["--rfc7946"]);
        assert!(!output.status.success());
        assert!(stderr(&output).contains(problem), "{}", stderr(&output));
        assert!(!refused.exists());
    }
}
