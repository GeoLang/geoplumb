use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use rusqlite::Connection;
use serde_json::{Value, json};
use terrano_core::{CogParams, Compression, GeoKeyDirectory, Raster, SampleFormat, write_cog};

fn geoplumb(arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_geoplumb"))
        .args(arguments)
        .output()
        .unwrap()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn toml_path(path: &Path) -> String {
    path.display().to_string().replace('\\', "/")
}

fn write_layers(dir: &Path) -> String {
    let classes = Raster::from_vec(
        300,
        200,
        (0..300 * 200).map(|index| f64::from(index % 7)).collect(),
        0.001,
        f64::NAN,
    )
    .unwrap();
    for (name, palette) in [("plain", None), ("palette", Some(vec![[0, 0, 257]; 256]))] {
        let params = CogParams {
            overview_levels: 0,
            geo_keys: GeoKeyDirectory::geographic(4326),
            origin_x: 7.0,
            origin_y: 47.0,
            pixel_width: 0.001,
            pixel_height: 0.001,
            compression: Compression::Deflate,
            format: SampleFormat::U8,
            nodata: Some(6.0.into()),
            palette,
            ..CogParams::default()
        };
        let mut file = std::fs::File::create(dir.join(format!("{name}.tif"))).unwrap();
        write_cog(&classes, &params, &mut file).unwrap();
    }
    let site = |name: &str, x: f64, height: Value| {
        json!({
            "type": "Feature",
            "properties": { "name": name, "height": height, "floors": 3, "open": true },
            "geometry": { "type": "Point", "coordinates": [x, 46.9] },
        })
    };
    let sites = json!({
        "type": "FeatureCollection",
        "features": [site("west", 7.05, json!(1)), site("east", 7.25, json!(2.5))],
    });
    std::fs::write(dir.join("sites.geojson"), sites.to_string()).unwrap();
    let source = |name: &str, kind: &str, file: &str| {
        format!(
            "[[layer]]\nname = \"{name}\"\nsource = {{ kind = \"{kind}\", path = \"{}\" }}\n",
            toml_path(&dir.join(file))
        )
    };
    let text = [
        source("plain", "cog", "plain.tif"),
        "gray = { min = 0.0, max = 6.0 }\n".into(),
        source("palette", "cog", "palette.tif"),
        source("sites", "geojson", "sites.geojson"),
        source("plain_tiles", "mbtiles_raster", "plain.mbtiles"),
        source("sites_mbtiles", "mbtiles", "sites.mbtiles"),
        source("sites_pmtiles", "pmtiles", "sites.pmtiles"),
    ]
    .concat();
    let path = dir.join("layers.toml");
    std::fs::write(&path, text).unwrap();
    path.display().to_string()
}

fn run(layers: &str, layer: &str, output: &Path, more: &[&str]) -> Output {
    let mut arguments = vec!["run", layers, layer, "-o", output.to_str().unwrap()];
    arguments.extend(more);
    geoplumb(&arguments)
}

fn pyramid(layers: &str, layer: &str, output: &Path) -> Output {
    geoplumb(&[
        "pyramid",
        layers,
        layer,
        "--bbox",
        "7.01,46.81,7.29,46.99",
        "--min-zoom",
        "8",
        "--max-zoom",
        "10",
        "-o",
        output.to_str().unwrap(),
    ])
}

fn file_names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort_unstable();
    names
}

#[test]
fn a_colour_table_is_refused_until_dtype_drops_it() {
    let dir = tempfile::tempdir().unwrap();
    let layers = write_layers(dir.path());
    let out = dir.path().join("out");
    std::fs::create_dir(&out).unwrap();
    for name in ["classes.nc", "classes.zarr"] {
        let refused = run(&layers, "palette", &out.join(name), &[]);
        assert!(stderr(&refused).contains("colour table"), "{name}");
        assert!(file_names(&out).is_empty(), "{name}");
        let written = run(&layers, "palette", &out.join(name), &["--dtype", "u8"]);
        assert!(written.status.success(), "{}", stderr(&written));
        assert_eq!(file_names(&out), [name]);
        match std::fs::metadata(out.join(name)).unwrap().is_dir() {
            true => std::fs::remove_dir_all(out.join(name)).unwrap(),
            false => std::fs::remove_file(out.join(name)).unwrap(),
        }
    }
}

#[test]
fn a_zarr_output_replaces_a_store_and_no_other_directory() {
    let dir = tempfile::tempdir().unwrap();
    let layers = write_layers(dir.path());
    let out = dir.path().join("out");
    let store = out.join("plain.zarr");
    let papers = out.join("papers.zarr");
    std::fs::create_dir_all(&papers).unwrap();
    std::fs::write(papers.join("letter.txt"), "kept").unwrap();

    let refused = run(&layers, "plain", &papers, &[]);
    assert!(
        stderr(&refused).contains("is not a zarr v3 store"),
        "{}",
        stderr(&refused)
    );
    assert_eq!(file_names(&papers), ["letter.txt"]);

    for _ in 0..2 {
        let written = run(&layers, "plain", &store, &[]);
        assert!(written.status.success(), "{}", stderr(&written));
        std::fs::write(store.join("stale"), "").unwrap();
    }
    std::fs::remove_file(store.join("stale")).unwrap();
    assert_eq!(
        file_names(&store),
        ["Band1", "crs", "lat", "lon", "zarr.json"]
    );
    assert_eq!(file_names(&out), ["papers.zarr", "plain.zarr"]);
}

fn directory_tiles(directory: &Path) -> BTreeMap<(u32, u32, u32), Vec<u8>> {
    let children = |path: &Path| -> Vec<(u32, PathBuf)> {
        std::fs::read_dir(path)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .map(|path| {
                let number = path.file_stem().unwrap().to_str().unwrap().parse().unwrap();
                (number, path)
            })
            .collect()
    };
    let mut tiles = BTreeMap::new();
    for (zoom, columns) in children(directory) {
        for (column, rows) in children(&columns) {
            for (row, path) in children(&rows) {
                tiles.insert((zoom, column, row), std::fs::read(path).unwrap());
            }
        }
    }
    tiles
}

#[test]
fn an_mbtiles_pyramid_has_the_directory_s_png_tiles_in_rows_from_the_south() {
    let dir = tempfile::tempdir().unwrap();
    let layers = write_layers(dir.path());
    let directory = dir.path().join("tiles");
    let archive = dir.path().join("plain.mbtiles");
    for output in [&directory, &archive] {
        let written = pyramid(&layers, "plain", output);
        assert!(written.status.success(), "{}", stderr(&written));
    }
    let connection = Connection::open(&archive).unwrap();
    let mut statement = connection
        .prepare("SELECT zoom_level, tile_column, tile_row, tile_data FROM tiles")
        .unwrap();
    let stored: BTreeMap<(u32, u32, u32), Vec<u8>> = statement
        .query_map([], |row| {
            let (zoom, column, south_row): (u32, u32, u32) =
                (row.get(0)?, row.get(1)?, row.get(2)?);
            Ok(((zoom, column, (1 << zoom) - 1 - south_row), row.get(3)?))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let expected = directory_tiles(&directory);
    assert!(expected.len() > 3);
    assert!(stored == expected, "the archive's tiles differ");
    let bounds: String = connection
        .query_row(
            "SELECT value FROM metadata WHERE name = 'bounds'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(bounds, "7.01,46.81,7.29,46.99");
}

#[test]
fn an_mbtiles_pyramid_reads_back_at_its_last_zoom() {
    let dir = tempfile::tempdir().unwrap();
    let layers = write_layers(dir.path());
    let archive = dir.path().join("plain.mbtiles");
    let written = pyramid(&layers, "plain", &archive);
    assert!(written.status.success(), "{}", stderr(&written));
    let copy = dir.path().join("copy.tif");
    let read = run(&layers, "plain_tiles", &copy, &[]);
    assert!(read.status.success(), "{}", stderr(&read));
    let info = |path: &Path| {
        let info = geoplumb(&["info", path.to_str().unwrap()]);
        String::from_utf8(info.stdout).unwrap()
    };
    let (tiles, copy) = (info(&archive), info(&copy));
    // 0.28 degrees of longitude is 203.9 pixels of zoom 10, and gdal rounds the bounds to whole pixels
    assert!(tiles.contains("size: 204 x "), "{tiles}");
    assert!(tiles.contains("tile size: 256"), "{tiles}");
    let line = |text: &str, key: &str| -> String {
        let found = text.lines().find(|line| line.starts_with(key));
        found.unwrap_or_else(|| panic!("no {key} in {text}")).into()
    };
    for key in ["size:", "bands: 4", "sample format: u8", "crs: EPSG:3857"] {
        assert_eq!(line(&tiles, key), line(&copy, key));
    }
}

#[test]
fn vector_archives_read_back_with_typed_fields() {
    let dir = tempfile::tempdir().unwrap();
    let layers = write_layers(dir.path());
    for archive in ["mbtiles", "pmtiles"] {
        let written = pyramid(
            &layers,
            "sites",
            &dir.path().join(format!("sites.{archive}")),
        );
        assert!(written.status.success(), "{}", stderr(&written));
        let path = dir.path().join(format!("sites.{archive}"));
        let info = geoplumb(&["info", path.to_str().unwrap()]);
        let info = String::from_utf8(info.stdout).unwrap();
        for line in [
            "layer: sites",
            "features: 2",
            "- floors: Integer\n",
            "- height: Real\n",
            "- name: String\n",
            "- open: Integer(Boolean)\n",
        ] {
            assert!(info.contains(line), "{archive}: no {line:?} in {info}");
        }
        let back = dir.path().join("back.geojson");
        let read = run(
            &layers,
            &format!("sites_{archive}"),
            &back,
            &[
                "--bbox",
                "7,46.8,7.3,47",
                "--crs",
                "EPSG:4326",
                "--resolution",
                "0.001",
            ],
        );
        assert!(read.status.success(), "{}", stderr(&read));
        let read: Value = serde_json::from_slice(&std::fs::read(&back).unwrap()).unwrap();
        let mut sites: Vec<(String, f64)> = read["features"]
            .as_array()
            .unwrap()
            .iter()
            .map(|site| {
                let properties = &site["properties"];
                (
                    properties["name"].as_str().unwrap().to_string(),
                    properties["height"].as_f64().unwrap(),
                )
            })
            .collect();
        sites.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(sites, [("east".into(), 2.5), ("west".into(), 1.0)]);
    }
}
