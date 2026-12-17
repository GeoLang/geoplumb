use std::path::{Path, PathBuf};

#[cfg(feature = "geoparquet")]
use geoplumb::elements::write_geoparquet;
use geoplumb::elements::{
    write_flatgeobuf, write_geojson_layer, write_geopackage, write_kml, write_postgis_table,
    write_rfc7946_layer, write_shapefile,
};
use geoplumb::export::ImageFormat;
use geoplumb::{Crs, VectorFeature};
use tempfile::{NamedTempFile, TempDir};

#[derive(Clone, Copy)]
pub(crate) enum OutputFormat {
    Tiff,
    Image(ImageFormat),
    Netcdf,
    Zarr,
    #[cfg(feature = "jp2")]
    Jp2,
    Vector(VectorFormat),
}

#[derive(Clone, Copy)]
pub(crate) enum VectorFormat {
    Geojson,
    Rfc7946Geojson,
    Gpkg,
    Flatgeobuf,
    #[cfg(feature = "geoparquet")]
    Geoparquet,
    Kml,
    Shapefile,
    Postgis,
}

pub(crate) fn postgis_connection(path: &Path) -> Option<&str> {
    path.to_str().and_then(|text| text.strip_prefix("PG:"))
}

pub(crate) fn output_format(output: &Path) -> Result<OutputFormat, String> {
    if postgis_connection(output).is_some() {
        return Ok(OutputFormat::Vector(VectorFormat::Postgis));
    }
    let extension = output
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase);
    match extension.as_deref() {
        Some("tif" | "tiff") => Ok(OutputFormat::Tiff),
        Some("png") => Ok(OutputFormat::Image(ImageFormat::Png)),
        Some("jpg" | "jpeg") => Ok(OutputFormat::Image(ImageFormat::Jpeg)),
        Some("webp") => Ok(OutputFormat::Image(ImageFormat::Webp)),
        Some("nc") => Ok(OutputFormat::Netcdf),
        Some("zarr") => Ok(OutputFormat::Zarr),
        #[cfg(feature = "jp2")]
        Some("jp2") => Ok(OutputFormat::Jp2),
        #[cfg(not(feature = "jp2"))]
        Some("jp2") => Err(
            "a .jp2 output needs a geoplumb built with the jp2 feature, this one was built without it"
                .into(),
        ),
        Some("geojson") => Ok(OutputFormat::Vector(VectorFormat::Geojson)),
        Some("gpkg") => Ok(OutputFormat::Vector(VectorFormat::Gpkg)),
        Some("fgb") => Ok(OutputFormat::Vector(VectorFormat::Flatgeobuf)),
        #[cfg(not(feature = "geoparquet"))]
        Some("parquet") => Err(crate::config::GEOPARQUET_NOT_BUILT.into()),
        #[cfg(feature = "geoparquet")]
        Some("parquet") => Ok(OutputFormat::Vector(VectorFormat::Geoparquet)),
        Some("kml") => Ok(OutputFormat::Vector(VectorFormat::Kml)),
        Some("shp") => Ok(OutputFormat::Vector(VectorFormat::Shapefile)),
        _ => Err(format!(
            "{}: the output is a .tif, .nc, .zarr, .jp2, .png, .jpg or .webp for a raster layer, or a \
             .geojson, .gpkg, .shp, .fgb, .parquet, .kml or PG:<connection> for a vector layer",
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

fn remove_if_present(path: &Path) -> Result<(), String> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(format!("{}: {e}", path.display()))
        }
        _ => Ok(()),
    }
}

pub(crate) fn replace_output(
    output: &Path,
    file: NamedTempFile,
    aux_xml: Option<String>,
) -> Result<(), String> {
    // btrfs flushes a file that is renamed over an existing one
    remove_if_present(output)?;
    file.persist(output)
        .map_err(|e| format!("{}: {}", output.display(), e.error))?;
    replace_aux_xml(output, aux_xml)
}

fn is_zarr_v3(directory: &Path) -> bool {
    directory.join("zarr.json").is_file()
}

pub(crate) struct TemporaryZarr {
    pub(crate) store: PathBuf,
    _directory: TempDir,
}

pub(crate) fn temporary_zarr(output: &Path) -> Result<TemporaryZarr, String> {
    if output.exists() && !is_zarr_v3(output) {
        return Err(format!(
            "{}: exists and is not a zarr v3 store, so it is not replaced",
            output.display()
        ));
    }
    let directory = output_directory(output);
    let directory = tempfile::tempdir_in(directory).map_err(|e| {
        format!(
            "no temp directory for the output in {}: {e}",
            directory.display()
        )
    })?;
    Ok(TemporaryZarr {
        // tempfile makes directories only their owner can read, and a store made inside one has the usual mode
        store: directory.path().join("store"),
        _directory: directory,
    })
}

pub(crate) fn replace_zarr(output: &Path, written: TemporaryZarr) -> Result<(), String> {
    let in_output = |e: std::io::Error| format!("{}: {e}", output.display());
    if is_zarr_v3(output) {
        std::fs::remove_dir_all(output).map_err(in_output)?;
    }
    std::fs::rename(&written.store, output).map_err(in_output)
}

fn write_shapefile_output(
    output: &Path,
    features: &[VectorFeature],
    crs: &Crs,
) -> Result<(), String> {
    let in_output = |message: String| format!("{}: {message}", output.display());
    let directory = tempfile::tempdir_in(output_directory(output))
        .map_err(|e| in_output(format!("no temp directory: {e}")))?;
    let name = output
        .file_name()
        .ok_or_else(|| in_output("has no file name".into()))?;
    let written = directory.path().join(name);
    let renamed = write_shapefile(&written, features, crs).map_err(|e| e.to_string())?;
    // gdal and esri software read these spatial indexes beside a .shp, and one of an earlier output hides features
    for extension in ["qix", "sbn", "sbx"] {
        remove_if_present(&output.with_extension(extension))?;
    }
    let side_files = ["shx", "dbf", "prj", "cpg"].map(|extension| {
        (
            written.with_extension(extension),
            output.with_extension(extension),
        )
    });
    for (from, to) in side_files
        .into_iter()
        .chain([(written, output.to_path_buf())])
    {
        remove_if_present(&to)?;
        std::fs::rename(&from, &to).map_err(|e| format!("{}: {e}", to.display()))?;
    }
    for field in renamed {
        eprintln!(
            "geoplumb: property {} is field {} of {}",
            field.property,
            field.field,
            output.display()
        );
    }
    replace_aux_xml(output, None)
}

impl VectorFormat {
    pub(crate) fn check_crs(self, crs: &Crs) -> Result<(), String> {
        match self {
            VectorFormat::Geojson if crs.epsg().is_none() => Err(format!(
                "{crs} has no EPSG code, which the crs member of a .geojson output needs"
            )),
            VectorFormat::Rfc7946Geojson if *crs != Crs::wgs84() => Err(format!(
                "rfc 7946 coordinates are lon/lat, so --rfc7946 takes features in EPSG:4326, \
                 not {crs}, run takes --crs EPSG:4326"
            )),
            VectorFormat::Kml if *crs != Crs::wgs84() => Err(format!(
                "kml coordinates are lon/lat, so a .kml output takes features in EPSG:4326, not \
                 {crs}, run takes --crs EPSG:4326"
            )),
            _ => Ok(()),
        }
    }
}

fn write_file_output(
    output: &Path,
    write: impl FnOnce(&mut NamedTempFile) -> geoplumb::Result<()>,
) -> Result<(), String> {
    let mut file = temporary_output(output)?;
    write(&mut file).map_err(|e| e.to_string())?;
    replace_output(output, file, None)
}

pub(crate) async fn write_vector_output(
    output: &Path,
    format: VectorFormat,
    layer: &str,
    features: Vec<VectorFeature>,
    crs: &Crs,
) -> Result<(), String> {
    match format {
        VectorFormat::Geojson => write_file_output(output, |file| {
            write_geojson_layer(file.as_file_mut(), layer, features, crs)
        }),
        VectorFormat::Rfc7946Geojson => write_file_output(output, |file| {
            write_rfc7946_layer(file.as_file_mut(), layer, features)
        }),
        // sqlite rolls back a failed write to an existing geopackage
        VectorFormat::Gpkg if output.exists() => {
            write_geopackage(output, layer, &features, crs).map_err(|e| e.to_string())
        }
        VectorFormat::Gpkg => write_file_output(output, |file| {
            write_geopackage(file.path(), layer, &features, crs)
        }),
        VectorFormat::Flatgeobuf => write_file_output(output, |file| {
            write_flatgeobuf(file.as_file_mut(), layer, &features, crs)
        }),
        #[cfg(feature = "geoparquet")]
        VectorFormat::Geoparquet => {
            write_file_output(output, |file| write_geoparquet(file.path(), &features, crs))
        }
        VectorFormat::Kml => write_file_output(output, |file| {
            write_kml(file.as_file_mut(), layer, &features)
        }),
        VectorFormat::Shapefile => write_shapefile_output(output, &features, crs),
        VectorFormat::Postgis => {
            let connection = postgis_connection(output)
                .expect("output_format gives Postgis only for a PG: output")
                .to_string();
            let (layer, crs) = (layer.to_string(), crs.clone());
            // postgres clients block on a runtime of their own, which panics on a tokio worker thread
            tokio::task::spawn_blocking(move || {
                write_postgis_table(&connection, &layer, &features, &crs)
            })
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())
        }
    }
}
