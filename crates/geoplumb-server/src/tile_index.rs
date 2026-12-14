use std::collections::HashMap;
use std::path::{Path, PathBuf};

use geoplumb::elements::write_geopackage;
use geoplumb::{Crs, VectorFeature};
use terrano_core::CogReader;
use topoi_core::geojson::{Feature, FeatureCollection, FeatureGeometry, write_geojson};
use topoi_core::{Coord, Polygon, Ring};

fn footprint(path: &Path) -> Result<(FeatureGeometry, Crs), String> {
    let in_file = |message: String| format!("{}: {message}", path.display());
    let file = std::fs::File::open(path).map_err(|e| in_file(e.to_string()))?;
    let reader = CogReader::open(file).map_err(|e| in_file(e.to_string()))?;
    let meta = reader.meta().map_err(|e| in_file(e.to_string()))?;
    let base = &reader.levels()[0];
    let crs = Crs::from_geo_keys(&meta.geo_keys).map_err(|e| in_file(e.to_string()))?;
    let left = meta.origin_x;
    let top = meta.origin_y;
    let right = left + base.width as f64 * meta.pixel_width;
    let bottom = top - base.height as f64 * meta.pixel_height;
    // gdaltindex starts the ring at the top left corner and goes clockwise
    let ring = Ring::new(vec![
        Coord::new(left, top),
        Coord::new(right, top),
        Coord::new(right, bottom),
        Coord::new(left, bottom),
        Coord::new(left, top),
    ]);
    Ok((
        FeatureGeometry::Polygon(Polygon::new(ring, Vec::new())),
        crs,
    ))
}

pub fn write_tile_index(files: &[PathBuf], output: &Path) -> Result<(), String> {
    let mut index_crs: Option<Crs> = None;
    let mut features = Vec::with_capacity(files.len());
    for (index, path) in files.iter().enumerate() {
        let (geometry, crs) = footprint(path)?;
        match &index_crs {
            Some(first) if *first != crs => {
                return Err(format!(
                    "{} is in {crs} and {} in {first}, and a tile index holds footprints in one crs",
                    path.display(),
                    files[0].display()
                ));
            }
            Some(_) => {}
            None => index_crs = Some(crs),
        }
        let location = path
            .to_str()
            .ok_or_else(|| format!("{} is not valid unicode", path.display()))?;
        features.push(VectorFeature {
            id: index as u64 + 1,
            geometry,
            properties: HashMap::from([("location".to_string(), location.into())]),
        });
    }
    let crs = index_crs.ok_or("a tile index needs at least one file")?;
    let extension = output.extension().and_then(|extension| extension.to_str());
    match extension.map(str::to_ascii_lowercase).as_deref() {
        Some("gpkg") => {
            // gdaltindex names the layer after the output file
            let layer = output
                .file_stem()
                .and_then(|stem| stem.to_str())
                .ok_or_else(|| format!("{} has no file name", output.display()))?;
            write_geopackage(output, layer, &features, &crs).map_err(|e| e.to_string())
        }
        Some("geojson") if crs != Crs::wgs84() => Err(format!(
            "geojson coordinates are lon/lat (rfc 7946), and the files are in {crs}, write a .gpkg"
        )),
        Some("geojson") => {
            let collection = FeatureCollection {
                features: features
                    .into_iter()
                    .map(|feature| Feature {
                        geometry: Some(feature.geometry),
                        properties: feature.properties,
                    })
                    .collect(),
            };
            std::fs::write(output, write_geojson(&collection))
                .map_err(|e| format!("{}: {e}", output.display()))
        }
        _ => Err(format!(
            "{}: a tile index is a .gpkg or a .geojson",
            output.display()
        )),
    }
}
