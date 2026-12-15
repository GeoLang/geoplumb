use std::io::Write;
use std::path::{Path, PathBuf};

#[cfg(feature = "geoparquet")]
use geoplumb::elements::write_geoparquet;
use geoplumb::elements::{write_flatgeobuf, write_geopackage, write_kml};
use geoplumb::export::ImageFormat;
use geoplumb::{Crs, VectorFeature};
use tempfile::NamedTempFile;
use topoi_core::geojson::{Feature, FeatureCollection, write_geojson_to};

#[derive(Clone, Copy)]
pub(crate) enum OutputFormat {
    Tiff,
    Image(ImageFormat),
    Vector(VectorFormat),
}

#[derive(Clone, Copy)]
pub(crate) enum VectorFormat {
    Geojson,
    Gpkg,
    Flatgeobuf,
    #[cfg(feature = "geoparquet")]
    Geoparquet,
    Kml,
}

pub(crate) fn output_format(output: &Path) -> Result<OutputFormat, String> {
    let extension = output
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase);
    match extension.as_deref() {
        Some("tif" | "tiff") => Ok(OutputFormat::Tiff),
        Some("png") => Ok(OutputFormat::Image(ImageFormat::Png)),
        Some("jpg" | "jpeg") => Ok(OutputFormat::Image(ImageFormat::Jpeg)),
        Some("webp") => Ok(OutputFormat::Image(ImageFormat::Webp)),
        Some("geojson") => Ok(OutputFormat::Vector(VectorFormat::Geojson)),
        Some("gpkg") => Ok(OutputFormat::Vector(VectorFormat::Gpkg)),
        Some("fgb") => Ok(OutputFormat::Vector(VectorFormat::Flatgeobuf)),
        #[cfg(not(feature = "geoparquet"))]
        Some("parquet") => Err(crate::config::GEOPARQUET_NOT_BUILT.into()),
        #[cfg(feature = "geoparquet")]
        Some("parquet") => Ok(OutputFormat::Vector(VectorFormat::Geoparquet)),
        Some("kml") => Ok(OutputFormat::Vector(VectorFormat::Kml)),
        _ => Err(format!(
            "{}: the output is a .tif, .png, .jpg or .webp for a raster layer, or a .geojson, \
             .gpkg, .fgb, .parquet or .kml for a vector layer",
            output.display()
        )),
    }
}

pub(crate) fn output_directory(output: &Path) -> &Path {
    output
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

pub(crate) fn temporary_output(output: &Path) -> Result<NamedTempFile, String> {
    let directory = output_directory(output);
    NamedTempFile::new_in(directory).map_err(|e| {
        format!(
            "no temp file for the output in {}: {e}",
            directory.display()
        )
    })
}

pub(crate) fn replace_aux_xml(output: &Path, aux_xml: Option<String>) -> Result<(), String> {
    let mut aux_path = output.as_os_str().to_owned();
    aux_path.push(".aux.xml");
    let aux_path = PathBuf::from(aux_path);
    let written = match aux_xml {
        Some(aux_xml) => std::fs::write(&aux_path, aux_xml),
        // gdal reads an .aux.xml srs before the tiff's geokeys, so one left by an earlier output overrides the crs
        None => std::fs::remove_file(&aux_path).or_else(|e| match e.kind() {
            std::io::ErrorKind::NotFound => Ok(()),
            _ => Err(e),
        }),
    };
    written.map_err(|e| format!("{}: {e}", aux_path.display()))
}

pub(crate) fn replace_output(
    output: &Path,
    file: NamedTempFile,
    aux_xml: Option<String>,
) -> Result<(), String> {
    // btrfs flushes a file that is renamed over an existing one
    if let Err(e) = std::fs::remove_file(output)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        return Err(format!("{}: {e}", output.display()));
    }
    file.persist(output)
        .map_err(|e| format!("{}: {}", output.display(), e.error))?;
    replace_aux_xml(output, aux_xml)
}

impl VectorFormat {
    pub(crate) fn check_crs(self, crs: &Crs) -> Result<(), String> {
        match self {
            VectorFormat::Geojson if *crs != Crs::wgs84() => Err(format!(
                "geojson coordinates are lon/lat (rfc 7946), so a .geojson output takes features \
                 in EPSG:4326, not {crs}"
            )),
            VectorFormat::Kml if *crs != Crs::wgs84() => Err(format!(
                "kml coordinates are lon/lat, so a .kml output takes features in EPSG:4326, not \
                 {crs}"
            )),
            _ => Ok(()),
        }
    }
}

pub(crate) fn write_vector_output(
    output: &Path,
    format: VectorFormat,
    layer: &str,
    features: Vec<VectorFeature>,
    crs: &Crs,
) -> Result<(), String> {
    let mut file = temporary_output(output)?;
    match format {
        VectorFormat::Geojson => {
            let collection = FeatureCollection {
                features: features
                    .into_iter()
                    .map(|feature| Feature {
                        geometry: Some(feature.geometry),
                        properties: feature.properties,
                    })
                    .collect(),
            };
            let path = file.path().to_path_buf();
            let mut writer = std::io::BufWriter::new(file.as_file_mut());
            write_geojson_to(&collection, &mut writer)
                .and_then(|()| writer.flush())
                .map_err(|e| format!("{}: {e}", path.display()))?;
        }
        VectorFormat::Gpkg => {
            // sqlite rolls back a failed write to an existing geopackage
            if output.exists() {
                return write_geopackage(output, layer, &features, crs).map_err(|e| e.to_string());
            }
            write_geopackage(file.path(), layer, &features, crs).map_err(|e| e.to_string())?;
        }
        VectorFormat::Flatgeobuf => {
            write_flatgeobuf(file.as_file_mut(), layer, &features, crs)
                .map_err(|e| e.to_string())?;
        }
        #[cfg(feature = "geoparquet")]
        VectorFormat::Geoparquet => {
            write_geoparquet(file.path(), &features, crs).map_err(|e| e.to_string())?;
        }
        VectorFormat::Kml => {
            write_kml(file.as_file_mut(), layer, &features).map_err(|e| e.to_string())?;
        }
    }
    replace_output(output, file, None)
}
