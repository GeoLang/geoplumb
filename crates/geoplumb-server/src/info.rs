use std::collections::BTreeMap;
use std::path::Path;

#[cfg(feature = "geoparquet")]
use geoplumb::elements::GeoparquetSrc;
use geoplumb::elements::vec_ops::geometry_type;
use geoplumb::elements::vector::geometry_envelope;
use geoplumb::elements::{
    FeatureQuery, FlatgeobufSrc, GpkgSrc, PostgisLayer, PostgisSrc, VrtDataset, feature_tables,
    geometry_tables, read_csv, read_shapefile,
};
use geoplumb::{Bbox, Crs, Source};
use serde_json::Value;
use topoi_core::geojson::{FeatureCollection, read_geojson};

use crate::cli::cog_info;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum FieldType {
    Boolean,
    Integer,
    Integer64,
    Real,
    String,
}

impl FieldType {
    fn of(value: &Value) -> Option<FieldType> {
        match value {
            Value::Null => None,
            Value::Bool(_) => Some(FieldType::Boolean),
            Value::Number(number) => Some(match number.as_i64() {
                Some(integer) if i32::try_from(integer).is_ok() => FieldType::Integer,
                Some(_) => FieldType::Integer64,
                None => FieldType::Real,
            }),
            Value::String(_) | Value::Array(_) | Value::Object(_) => Some(FieldType::String),
        }
    }

    fn ogr_name(self) -> &'static str {
        match self {
            FieldType::Boolean => "Integer(Boolean)",
            FieldType::Integer => "Integer",
            FieldType::Integer64 => "Integer64",
            FieldType::Real => "Real",
            FieldType::String => "String",
        }
    }
}

fn summary_text<'a>(
    name: &str,
    geometry: &str,
    features: u64,
    extent: Option<Bbox>,
    crs: Option<&Crs>,
    fields: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> String {
    let extent = match extent {
        Some(extent) => format!(
            "{}, {}, {}, {}",
            extent.min_x, extent.min_y, extent.max_x, extent.max_y
        ),
        None => "none".to_string(),
    };
    let mut lines = vec![
        format!("layer: {name}"),
        format!("geometry: {geometry}"),
        format!("features: {features}"),
        format!("extent: {extent}"),
        format!(
            "crs: {}",
            crs.map_or("none".to_string(), |crs| crs.to_string())
        ),
        "fields:".to_string(),
    ];
    lines.extend(
        fields
            .into_iter()
            .map(|(field, kind)| format!("- {field}: {kind}")),
    );
    lines.join("\n") + "\n"
}

fn layer_summary(name: &str, collection: &FeatureCollection, crs: Option<&Crs>) -> String {
    let geometries: Vec<_> = collection
        .features
        .iter()
        .filter_map(|feature| feature.geometry.as_ref())
        .collect();
    let mut kinds = geometries.iter().map(|geometry| geometry_type(geometry));
    let geometry = match kinds.next() {
        Some(first) if kinds.all(|kind| kind == first) => first,
        Some(_) => "Geometry",
        None => "None",
    };
    // geometry_envelope gives an empty geometry an infinite envelope
    let extent = geometries
        .iter()
        .map(|geometry| geometry_envelope(geometry))
        .filter(|envelope| envelope.min_x.is_finite())
        .reduce(|a, b| a.union(&b))
        .map(|envelope| {
            Bbox::new(
                envelope.min_x,
                envelope.min_y,
                envelope.max_x,
                envelope.max_y,
            )
        });
    let mut fields: BTreeMap<&str, Option<FieldType>> = BTreeMap::new();
    for feature in &collection.features {
        for (field, value) in &feature.properties {
            let seen = fields.entry(field).or_default();
            // ogr's geojson driver widens a field's type in FieldType's order
            *seen = (*seen).max(FieldType::of(value));
        }
    }
    // ogr types a field holding only nulls as a string
    let fields = fields
        .into_iter()
        .map(|(field, kind)| (field, kind.unwrap_or(FieldType::String).ogr_name()));
    summary_text(
        name,
        geometry,
        collection.features.len() as u64,
        extent,
        crs,
        fields,
    )
}

fn vrt_info(path: &Path) -> Result<String, String> {
    let dataset = VrtDataset::read(path).map_err(|e| e.to_string())?;
    let mut lines = vec![
        format!("size: {} x {}", dataset.columns, dataset.rows),
        format!("bands: {}", dataset.bands.len()),
        format!("crs: {}", dataset.crs),
        format!(
            "geotransform: {}, {}, 0, {}, 0, {}",
            dataset.origin_x, dataset.pixel_size, dataset.origin_y, -dataset.pixel_size
        ),
    ];
    lines.extend(dataset.bands.iter().enumerate().map(|(index, band)| {
        let nodata = band
            .nodata
            .map_or("none".to_string(), |value| value.to_string());
        format!(
            "- band {}: {}, nodata {nodata}, {} sources",
            index + 1,
            band.format.name(),
            band.sources.len()
        )
    }));
    Ok(lines.join("\n") + "\n")
}

fn postgis_info(connection: &str) -> Result<String, String> {
    let summaries = geometry_tables(connection)
        .and_then(|tables| {
            tables
                .iter()
                .map(|table| {
                    let source = PostgisSrc::open(&PostgisLayer {
                        connection: connection.to_string(),
                        query: FeatureQuery::Table(table.table.clone()),
                        geometry_column: Some(table.geometry_column.clone()),
                        crs: None,
                    })?;
                    Ok(summary_text(
                        &table.layer,
                        table.geometry_type,
                        source.features_count()?,
                        source.extent(),
                        Some(source.crs()),
                        source.ogr_field_types(),
                    ))
                })
                .collect::<geoplumb::Result<Vec<_>>>()
        })
        .map_err(|e| e.to_string())?;
    Ok(summaries.join("\n"))
}

pub fn file_info(path: &Path, csv_coordinates: Option<(&str, &str)>) -> Result<String, String> {
    if let Some(connection) = path.to_str().and_then(|text| text.strip_prefix("PG:")) {
        if csv_coordinates.is_some() {
            return Err("--x and --y name the coordinate columns of a csv".to_string());
        }
        return postgis_info(connection);
    }
    let in_file = |message: String| format!("{}: {message}", path.display());
    let stem = || {
        path.file_stem()
            .and_then(|stem| stem.to_str())
            .ok_or_else(|| in_file("the file name is not utf-8".to_string()))
    };
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase);
    match (extension.as_deref(), csv_coordinates) {
        (Some("csv"), Some((x, y))) => {
            let collection = read_csv(path, x, y).map_err(|e| e.to_string())?;
            Ok(layer_summary(stem()?, &collection, None))
        }
        (Some("csv"), None) => Err(in_file(
            "a csv names its coordinate columns with --x and --y".to_string(),
        )),
        (_, Some(_)) => Err(in_file(
            "--x and --y name the coordinate columns of a csv".to_string(),
        )),
        (Some("geojson" | "json"), None) => {
            let text = std::fs::read_to_string(path).map_err(|e| in_file(e.to_string()))?;
            let collection = read_geojson(&text).map_err(|e| in_file(e.to_string()))?;
            Ok(layer_summary(stem()?, &collection, Some(&Crs::wgs84())))
        }
        (Some("shp"), None) => {
            let (collection, crs) = read_shapefile(path, None).map_err(|e| e.to_string())?;
            Ok(layer_summary(stem()?, &collection, Some(&crs)))
        }
        (Some("fgb"), None) => {
            let source = FlatgeobufSrc::open_path(path, None).map_err(|e| e.to_string())?;
            let fields = source.ogr_field_types().map_err(|e| e.to_string())?;
            Ok(summary_text(
                source.layer(),
                source.ogr_geometry_type(),
                source.features_count(),
                source.extent(),
                Some(source.crs()),
                fields,
            ))
        }
        (Some("gpkg"), None) => {
            let summaries = feature_tables(path)
                .and_then(|tables| {
                    tables
                        .iter()
                        .map(|table| {
                            let source = GpkgSrc::open(path, Some(table), None)?;
                            let collection = source.read_features()?;
                            Ok(layer_summary(table, &collection, Some(source.crs())))
                        })
                        .collect::<geoplumb::Result<Vec<_>>>()
                })
                .map_err(|e| e.to_string())?;
            Ok(summaries.join("\n"))
        }
        #[cfg(not(feature = "geoparquet"))]
        (Some("parquet"), None) => Err(crate::config::GEOPARQUET_NOT_BUILT.to_string()),
        #[cfg(feature = "geoparquet")]
        (Some("parquet"), None) => {
            let source = GeoparquetSrc::open_path(path, None).map_err(|e| e.to_string())?;
            let fields = source
                .property_types()
                .iter()
                .map(|(field, kind)| (field.as_str(), kind.ogr_name()));
            Ok(summary_text(
                stem()?,
                source.ogr_geometry_type(),
                source.features_count(),
                source.extent(),
                Some(source.crs()),
                fields,
            ))
        }
        (Some("vrt"), None) => vrt_info(path),
        _ => cog_info(path),
    }
}
