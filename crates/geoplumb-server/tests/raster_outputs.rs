use std::collections::{BTreeMap, BTreeSet};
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

fn pyramid_arguments<'a>(
    layers: &'a str,
    layer: &'a str,
    bbox: &'a str,
    min_zoom: &'a str,
    output: &'a Path,
) -> [&'a str; 11] {
    [
        "pyramid",
        layers,
        layer,
        "--bbox",
        bbox,
        "--min-zoom",
        min_zoom,
        "--max-zoom",
        "10",
        "-o",
        output.to_str().unwrap(),
    ]
}

fn pyramid(layers: &str, layer: &str, output: &Path) -> Output {
    geoplumb(&pyramid_arguments(
        layers,
        layer,
        "7.01,46.81,7.29,46.99",
        "8",
        output,
    ))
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

fn build_overviews(layers: &str, layer: &str, bbox: &str, output: &Path) -> Output {
    let mut arguments = pyramid_arguments(layers, layer, bbox, "8", output).to_vec();
    arguments.push("--overviews-only");
    geoplumb(&arguments)
}

fn printed_tile_count(output: &Output) -> usize {
    assert!(output.status.success(), "{}", stderr(output));
    let line = String::from_utf8_lossy(&output.stdout);
    line.split(' ').next().unwrap().parse().unwrap()
}

// the test raster ends at 7.3 degrees east, so the last tile column is empty
const BBOX_PAST_THE_RASTER: &str = "6.9,46.7,7.6,47.1";

#[test]
fn pyramid_shards_run_at_once_write_each_tile_of_the_whole_run_once() {
    let dir = tempfile::tempdir().unwrap();
    let layers = write_layers(dir.path());
    let bbox = BBOX_PAST_THE_RASTER;
    for (layer, shard_min_zoom) in [("plain", "10"), ("sites", "8")] {
        let whole = dir.path().join(format!("{layer}-whole"));
        let written = geoplumb(&pyramid_arguments(&layers, layer, bbox, "8", &whole));
        assert!(written.status.success(), "{}", stderr(&written));
        let whole = directory_tiles(&whole);
        let distinct: BTreeSet<&Vec<u8>> = whole.values().collect();
        assert!(distinct.len() < whole.len(), "{layer} has no empty tiles");
        for count in [2, 3, whole.len() + 2] {
            let output = dir.path().join(format!("{layer}-{count}"));
            let shards: Vec<_> = (0..count)
                .map(|index| {
                    Command::new(env!("CARGO_BIN_EXE_geoplumb"))
                        .args(pyramid_arguments(
                            &layers,
                            layer,
                            bbox,
                            shard_min_zoom,
                            &output,
                        ))
                        .args(["--shard", &format!("{index}/{count}")])
                        .stdout(std::process::Stdio::piped())
                        .spawn()
                        .unwrap()
                })
                .collect();
            let mut written: usize = shards
                .into_iter()
                .map(|shard| printed_tile_count(&shard.wait_with_output().unwrap()))
                .sum();
            if layer == "plain" {
                written += printed_tile_count(&build_overviews(&layers, layer, bbox, &output));
            }
            assert_eq!(written, whole.len(), "{layer} in {count} shards");
            assert!(
                directory_tiles(&output) == whole,
                "{layer} in {count} shards differs"
            );
        }
    }
}

#[test]
fn overviews_name_a_missing_or_cut_off_top_zoom_tile() {
    let dir = tempfile::tempdir().unwrap();
    let layers = write_layers(dir.path());
    let output = dir.path().join("tiles");
    let bbox = BBOX_PAST_THE_RASTER;
    let top = geoplumb(&pyramid_arguments(&layers, "plain", bbox, "10", &output));
    assert!(top.status.success(), "{}", stderr(&top));
    let tiles = directory_tiles(&output);
    let (&(zoom, column, row), empty_tile) = tiles.last_key_value().unwrap();
    let equal_tiles = tiles.values().filter(|tile| *tile == empty_tile).count();
    assert!(equal_tiles > 1, "the last tile is not empty");
    let path = output.join(format!("{zoom}/{column}/{row}.png"));

    std::fs::remove_file(&path).unwrap();
    let refused = build_overviews(&layers, "plain", bbox, &output);
    assert!(!refused.status.success());
    let name = format!("tile {zoom}/{column}/{row}");
    assert!(stderr(&refused).contains(&name), "{}", stderr(&refused));

    std::fs::write(&path, &empty_tile[..empty_tile.len() / 2]).unwrap();
    let refused = build_overviews(&layers, "plain", bbox, &output);
    assert!(!refused.status.success());
    let name = format!("tile {}/{}/{}", zoom - 1, column / 2, row / 2);
    assert!(stderr(&refused).contains(&name), "{}", stderr(&refused));
}

#[test]
fn shards_and_overviews_a_pyramid_cannot_be_split_into_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let layers = write_layers(dir.path());
    let bbox = "7.01,46.81,7.29,46.99";
    let refusal = |layer: &str, min_zoom: &str, output: &Path, more: &[&str]| {
        let mut arguments = pyramid_arguments(&layers, layer, bbox, min_zoom, output).to_vec();
        arguments.extend(more);
        let refused = geoplumb(&arguments);
        assert!(!refused.status.success(), "{layer} {more:?} was taken");
        assert!(!output.exists());
        stderr(&refused)
    };
    let tiles = dir.path().join("tiles");
    for shard in ["3/3", "0/0", "a/b", "1", "1/", "/2", "0/2/3", "1.5/2", ""] {
        let message = refusal("plain", "10", &tiles, &["--shard", shard]);
        assert!(
            message.contains("is not <i>/<n> with i from 0 to n - 1"),
            "{message}"
        );
    }
    for name in ["plain.mbtiles", "plain.pmtiles"] {
        for part in [&["--shard", "0/2"][..], &["--overviews-only"]] {
            let message = refusal("plain", "10", &dir.path().join(name), part);
            assert!(message.contains("is one file"), "{message}");
        }
    }
    let message = refusal("plain", "8", &tiles, &["--shard", "0/2"]);
    assert!(
        message.contains("--min-zoom 10") && message.contains("--min-zoom 8 --overviews-only"),
        "{message}"
    );
    let message = refusal("sites", "8", &tiles, &["--overviews-only"]);
    assert!(
        message.contains("applies to a raster layer, and the zooms of vector layer sites"),
        "{message}"
    );
    let message = refusal("plain", "10", &tiles, &["--overviews-only"]);
    assert!(message.contains("needs --min-zoom below"), "{message}");
}
