use std::collections::BTreeMap;
use std::path::Path;

#[cfg(feature = "geoparquet")]
use geoplumb::caps::format_label;
use geoplumb::elements::GeoparquetSrc;
use geoplumb::elements::Jp2Dataset;
use geoplumb::elements::filegdb::GeometryDefinition;
use geoplumb::elements::sensor_ortho::SceneProduct;
use geoplumb::elements::vec_ops::geometry_type;
use geoplumb::elements::vector::{OgrFieldType, geometries_extent};
use geoplumb::elements::{
    DomainKind, ESRIJSON_URL_LAYER, FeatureQuery, FieldDomain, FileGdbTable, FlatgeobufSrc,
    GPX_LAYERS, Geodatabase, GpkgSrc, MbtilesImages, OgrLayer, OsmLayer, PostgisLayer, PostgisSrc,
    RangeBound, RasterFile, RasterFileFormat, Relationship, Sentinel2Product, SqliteDatabase,
    StoredRaster, VectorTileFormat, VrtDataset, feature_tables, geojson_crs, geometry_tables,
    is_esrijson, is_likely_esrijson_url, is_sentinel2_product, is_sqlite, mbtiles_format, read_csv,
    read_dxf, read_esrijson, read_esrijson_url, read_gml, read_gpx_layer, read_kml, read_mapinfo,
    read_osm, read_shapefile, vector_tile_layers,
};
use geoplumb::{Bbox, Crs, Source};
use topoi_core::geojson::{FeatureCollection, read_geojson};

use crate::cli::{cog_info, scene_info, sentinel1_info};
use crate::config::MBTILES_RASTER_BANDS;
use crate::output::postgis_connection;

fn summary_text<'a>(
    name: &str,
    geometry: &str,
    features: u64,
    extent: Option<Bbox>,
    crs: Option<String>,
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
        format!("crs: {}", crs.as_deref().unwrap_or("none")),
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
    let extent = geometries_extent(geometries.iter().copied());
    let mut fields: BTreeMap<&str, Option<OgrFieldType>> = BTreeMap::new();
    for feature in &collection.features {
        for (field, value) in &feature.properties {
            let seen = fields.entry(field).or_default();
            // ogr's geojson driver widens a field's type in OgrFieldType's order
            *seen = (*seen).max(OgrFieldType::of(value));
        }
    }
    // ogr types a field holding only nulls as a string
    let fields = fields
        .into_iter()
        .map(|(field, kind)| (field, kind.unwrap_or(OgrFieldType::String).ogr_name()));
    summary_text(
        name,
        geometry,
        collection.features.len() as u64,
        extent,
        crs.map(Crs::to_string),
        fields,
    )
}

fn ogr_layer_summary(name: &str, read: geoplumb::Result<OgrLayer>) -> String {
    let read = match read {
        Ok(read) => read,
        Err(error) => return format!("layer: {name}\nerror: {error}\n"),
    };
    summary_text(
        name,
        read.ogr_geometry_type,
        read.collection.features.len() as u64,
        read.extent,
        read.crs.as_ref().map(Crs::to_string),
        read.ogr_field_types
            .iter()
            .map(|(field, kind)| (field.as_str(), *kind)),
    )
}

fn filegdb_crs_text(geometry: &GeometryDefinition) -> Option<String> {
    // geoplumb::Crs keeps only the horizontal part of a compound crs, so the name comes from the spatial reference
    match geometry.crs.as_ref()?.epsg() {
        Some(code) => Some(format!("EPSG:{code}")),
        None => geometry.crs_name().map(str::to_string),
    }
}

fn filegdb_table_summary(table: &FileGdbTable) -> String {
    let geometry = table.geometry.as_ref();
    let summary = summary_text(
        &table.name,
        &geometry.map_or("None".to_string(), |geometry| geometry.ogc_name()),
        table.row_count() as u64,
        geometry.and_then(|geometry| geometry.extent),
        geometry.and_then(filegdb_crs_text),
        std::iter::empty(),
    );
    let mut text = summary
        .strip_suffix("fields:\n")
        .expect("summary_text ends with the fields heading")
        .to_string();
    let resolution = geometry.map(|geometry| geometry.resolution);
    let resolutions: Vec<String> = [
        ("xy", resolution.and_then(|resolution| resolution.xy)),
        ("z", resolution.and_then(|resolution| resolution.z)),
        ("m", resolution.and_then(|resolution| resolution.m)),
    ]
    .into_iter()
    .filter_map(|(axis, value)| Some(format!("{axis} {}", value?)))
    .collect();
    if !resolutions.is_empty() {
        text += &format!("coordinate resolution: {}\n", resolutions.join(", "));
    }
    text += "fields:\n";
    for field in &table.fields {
        text += &format!("- {}: {}\n", field.name, field.ogr_type());
        if let Some(alias) = &field.alias {
            text += &format!("  alias: {alias}\n");
        }
        if let Some(domain) = &field.domain {
            text += &format!("  domain: {domain}\n");
        }
        if !field.nullable {
            text += "  nullable: false\n";
        }
    }
    text
}

fn range_bound_text(bound: RangeBound) -> String {
    match bound {
        RangeBound::Integer(value) => value.to_string(),
        RangeBound::Real(value) => value.to_string(),
        RangeBound::DateTime(value) => value.to_string(),
    }
}

fn domain_summary(domain: &FieldDomain) -> String {
    let field_type = match domain.field_type.ogr_subtype() {
        "None" => domain.field_type.ogr_type().to_string(),
        subtype => format!("{}({subtype})", domain.field_type.ogr_type()),
    };
    let (kind, details) = match &domain.kind {
        DomainKind::Coded(values) => (
            "coded",
            std::iter::once("values:".to_string())
                .chain(values.iter().map(|value| match value.label.as_str() {
                    "" => format!("- {}:", value.code),
                    label => format!("- {}: {label}", value.code),
                }))
                .collect(),
        ),
        DomainKind::Range { minimum, maximum } => (
            "range",
            vec![
                format!("minimum: {}", range_bound_text(*minimum)),
                format!("maximum: {}", range_bound_text(*maximum)),
            ],
        ),
    };
    let mut lines = vec![format!("domain: {}", domain.name)];
    if !domain.description.is_empty() {
        lines.push(format!("description: {}", domain.description));
    }
    lines.extend([
        format!("type: {kind}"),
        format!("field type: {field_type}"),
        format!("split policy: {}", domain.split_policy),
        format!("merge policy: {}", domain.merge_policy),
    ]);
    lines.extend(details);
    lines.join("\n") + "\n"
}

fn relationship_summary(relationship: &Relationship) -> String {
    let mut lines = vec![
        format!("relationship: {}", relationship.name),
        format!("type: {}", relationship.relationship_type),
        format!("related table type: {}", relationship.related_table_type),
        format!("cardinality: {}", relationship.cardinality),
        format!("left table: {}", relationship.left_table_name),
        format!("right table: {}", relationship.right_table_name),
        format!("left fields: {}", relationship.left_table_fields.join(", ")),
        format!(
            "right fields: {}",
            relationship.right_table_fields.join(", ")
        ),
    ];
    if let Some(mapping_table) = &relationship.mapping_table_name {
        lines.extend([
            format!("mapping table: {mapping_table}"),
            format!(
                "left mapping fields: {}",
                relationship.left_mapping_table_fields.join(", ")
            ),
            format!(
                "right mapping fields: {}",
                relationship.right_mapping_table_fields.join(", ")
            ),
        ]);
    }
    for (label, text) in [
        ("forward label", &relationship.forward_path_label),
        ("backward label", &relationship.backward_path_label),
    ] {
        if !text.is_empty() {
            lines.push(format!("{label}: {text}"));
        }
    }
    lines.join("\n") + "\n"
}

fn geodatabase_info(path: &Path) -> Result<String, String> {
    let geodatabase = Geodatabase::open(path).map_err(|e| e.to_string())?;
    let mut summaries: Vec<String> = geodatabase
        .layers()
        .iter()
        .map(|layer| match geodatabase.table(layer) {
            Ok(table) => filegdb_table_summary(&table),
            Err(error) => format!("layer: {layer}\nerror: {error}\n"),
        })
        .collect();
    summaries.extend(geodatabase.domains().iter().map(domain_summary));
    summaries.extend(geodatabase.relationships().iter().map(relationship_summary));
    Ok(summaries.join("\n"))
}

pub(crate) fn geotransform_line(geotransform: &[f64; 6]) -> String {
    let numbers = geotransform.map(|number| number.to_string());
    format!("geotransform: {}", numbers.join(", "))
}

fn vrt_info(path: &Path) -> Result<String, String> {
    let dataset = VrtDataset::read(path).map_err(|e| e.to_string())?;
    let mut lines = vec![
        format!("size: {} x {}", dataset.columns, dataset.rows),
        format!("bands: {}", dataset.bands.len()),
        format!("crs: {}", dataset.crs),
        geotransform_line(&dataset.geotransform),
    ];
    lines.extend(dataset.bands.iter().enumerate().map(|(index, band)| {
        let nodata = band
            .nodata
            .map_or("none".to_string(), |value| value.to_string());
        format!(
            "- band {}: {}, nodata {nodata}, {} sources",
            index + 1,
            format_label(band.format),
            band.sources.len()
        )
    }));
    Ok(lines.join("\n") + "\n")
}

fn uniform_or_each(values: Vec<String>) -> String {
    match values.iter().all(|value| *value == values[0]) {
        true => values[0].clone(),
        false => values.join(", "),
    }
}

fn raster_file_info(path: &Path, format: RasterFileFormat) -> Result<String, String> {
    let StoredRaster {
        cells: file,
        geotransform,
    } = RasterFile::read_cells(path, format, None).map_err(|e| e.to_string())?;
    let formats = file
        .bands
        .iter()
        .map(|band| format_label(band.format()).to_string())
        .collect();
    let nodata = file
        .nodata
        .iter()
        .map(|nodata| nodata.map_or("none".to_string(), |value| value.to_string()))
        .collect();
    let crs = file.crs.as_ref().map_or("none".to_string(), Crs::to_string);
    let lines = [
        format!("format: {}", format.gdal_driver()),
        format!("size: {} x {}", file.width(), file.height()),
        format!("bands: {}", file.bands.len()),
        format!("sample format: {}", uniform_or_each(formats)),
        format!("crs: {crs}"),
        geotransform_line(&geotransform),
        format!("nodata: {}", uniform_or_each(nodata)),
    ];
    Ok(lines.join("\n") + "\n")
}

fn vector_tile_info(path: &Path, format: VectorTileFormat) -> Result<String, String> {
    let layers = vector_tile_layers(path, format).map_err(|e| e.to_string())?;
    let summaries: Vec<String> = layers
        .iter()
        .map(|layer| {
            summary_text(
                &layer.name,
                layer.ogr_geometry_type,
                layer.features,
                layer.extent,
                Some(Crs::web_mercator().to_string()),
                layer
                    .ogr_field_types
                    .iter()
                    .map(|(name, kind)| (name.as_str(), *kind)),
            )
        })
        .collect();
    Ok(summaries.join("\n"))
}

fn mbtiles_raster_info(path: &Path) -> Result<String, String> {
    let images = MbtilesImages::open(path).map_err(|e| e.to_string())?;
    let sizes: Vec<String> = images
        .finest_first_sizes()
        .iter()
        .map(|(columns, rows)| format!("{columns} x {rows}"))
        .collect();
    let mut lines = vec![
        "format: MBTiles".to_string(),
        format!("size: {}", sizes[0]),
        format!("bands: {MBTILES_RASTER_BANDS}"),
        "sample format: u8".to_string(),
        format!("crs: {}", Crs::web_mercator()),
        geotransform_line(&images.geotransform()),
        format!("tile size: {}", images.tile_px()),
        "nodata: none".to_string(),
    ];
    match &sizes[1..] {
        [] => lines.push("overviews: none".to_string()),
        overviews => {
            lines.push("overviews:".to_string());
            lines.extend(overviews.iter().map(|size| format!("- {size}")));
        }
    }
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
                        Some(source.crs().to_string()),
                        source.ogr_field_types(),
                    ))
                })
                .collect::<geoplumb::Result<Vec<_>>>()
        })
        .map_err(|e| e.to_string())?;
    Ok(summaries.join("\n"))
}

fn jp2_info(path: &Path) -> Result<String, String> {
    let dataset = Jp2Dataset::read(path).map_err(|e| e.to_string())?;
    let nodata: Vec<String> = dataset
        .nodata
        .iter()
        .map(|nodata| nodata.map_or("none".to_string(), |value| value.to_string()))
        .collect();
    let mut lines = vec![
        format!("size: {} x {}", dataset.columns, dataset.rows),
        format!("bands: {}", dataset.bands()),
        format!("sample format: {}", dataset.format.name()),
        format!("bits: {}", dataset.bits),
        format!("crs: {}", dataset.crs),
        format!(
            "geotransform: {}, {}, 0, {}, 0, {}",
            dataset.origin_x, dataset.pixel_size, dataset.origin_y, -dataset.pixel_size
        ),
        format!(
            "compression: {}",
            if dataset.lossy { "lossy" } else { "lossless" }
        ),
        format!("tiles: {} x {}", dataset.tile_columns, dataset.tile_rows),
        format!("resolution levels: {}", dataset.resolution_levels),
        format!("nodata: {}", nodata.join(", ")),
        format!(
            "palette: {}",
            dataset
                .palette
                .as_ref()
                .map_or("none".to_string(), |palette| format!(
                    "{} entries",
                    palette.len()
                ))
        ),
    ];
    if dataset.overviews.is_empty() {
        lines.push("overviews: none".to_string());
    } else {
        lines.push("overviews:".to_string());
        lines.extend(
            dataset
                .overviews
                .iter()
                .map(|level| format!("- {} x {}", level.columns, level.rows)),
        );
    }
    Ok(lines.join("\n") + "\n")
}

fn sentinel2_info(directory: &Path) -> Result<String, String> {
    let product = Sentinel2Product::open(directory).map_err(|e| e.to_string())?;
    let mut lines = vec![
        format!("level: {}", product.level),
        format!("satellite: {}", product.satellite),
        format!("sensing start: {}", product.sensing_start),
        format!("processing baseline: {}", product.baseline),
        format!("crs: {}", product.crs),
        format!("nodata count: {}", product.nodata),
        format!("saturated count: {}", product.saturated),
        "bands:".to_string(),
    ];
    lines.extend(product.images.iter().map(|image| {
        let pixel_size = f64::from(image.band.resolution());
        let geotransform = [
            image.origin_x,
            pixel_size,
            0.0,
            image.origin_y,
            0.0,
            -pixel_size,
        ];
        let values = match image.scaling {
            Some(scaling) => format!(
                "offset {}, quantification value {}",
                scaling.offset, scaling.quantification
            ),
            None => "class codes".to_string(),
        };
        let missing = match image.path.exists() {
            true => "",
            false => ", image file missing",
        };
        format!(
            "- {}: {} x {}, {}, {values}{missing}",
            image.band.name(),
            image.columns,
            image.rows,
            geotransform_line(&geotransform)
        )
    }));
    Ok(lines.join("\n") + "\n")
}

fn sqlite_info(path: &Path) -> Result<String, String> {
    let mut head = [0; 100];
    std::fs::File::open(path)
        .and_then(|mut file| std::io::Read::read_exact(&mut file, &mut head))
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if !is_sqlite(&head) {
        return Err(format!("{}: is not a sqlite database", path.display()));
    }
    let database = SqliteDatabase::open(path).map_err(|e| e.to_string())?;
    let summaries: Vec<String> = database
        .layer_names()
        .iter()
        .map(|layer| ogr_layer_summary(layer, database.read_layer(layer)))
        .collect();
    Ok(summaries.join("\n"))
}

pub fn file_info(path: &Path, csv_coordinates: Option<(&str, &str)>) -> Result<String, String> {
    if let Some(connection) = postgis_connection(path) {
        if csv_coordinates.is_some() {
            return Err("--x and --y name the coordinate columns of a csv".to_string());
        }
        return postgis_info(connection);
    }
    if let Some(url) = path
        .to_str()
        .filter(|text| text.starts_with("http://") || text.starts_with("https://"))
    {
        if !is_likely_esrijson_url(url) {
            return Err(format!(
                "{url}: info reads a url only as an ArcGIS query, one with f=json, f=pjson or resultRecordCount="
            ));
        }
        let read = read_esrijson_url(url).map_err(|e| e.to_string())?;
        return Ok(ogr_layer_summary(ESRIJSON_URL_LAYER, Ok(read)));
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
    // gdal's MVT driver opens a directory named for a zoom level as a tileset
    let zoom_directory = path.is_dir()
        && path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.parse::<u8>().is_ok());
    match (extension.as_deref(), csv_coordinates) {
        (_, None) if zoom_directory => vector_tile_info(path, VectorTileFormat::Mvt),
        (Some("mbtiles"), None) => {
            let format = mbtiles_format(path).map_err(|e| e.to_string())?;
            match format.as_deref() {
                Some("pbf") => vector_tile_info(path, VectorTileFormat::Mbtiles),
                _ => mbtiles_raster_info(path),
            }
        }
        (Some("pmtiles"), None) => vector_tile_info(path, VectorTileFormat::Pmtiles),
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
            if is_esrijson(text.as_bytes()) {
                let read = read_esrijson(path).map_err(|e| e.to_string())?;
                return Ok(ogr_layer_summary(stem()?, Ok(read)));
            }
            let collection = read_geojson(&text).map_err(|e| in_file(e.to_string()))?;
            let crs = geojson_crs(&text).map_err(|e| in_file(e.to_string()))?;
            Ok(layer_summary(stem()?, &collection, Some(&crs)))
        }
        (Some("shp"), None) => {
            let (collection, crs) = read_shapefile(path, None).map_err(|e| e.to_string())?;
            Ok(layer_summary(stem()?, &collection, Some(&crs)))
        }
        (Some("gdb"), None) => geodatabase_info(path),
        (Some("gpx"), None) => {
            let summaries: Vec<String> = GPX_LAYERS
                .iter()
                .map(|layer| ogr_layer_summary(layer, read_gpx_layer(path, layer)))
                .collect();
            Ok(summaries.join("\n"))
        }
        (Some("gml"), None) => {
            let file = read_gml(path).map_err(|e| e.to_string())?;
            let summaries: Vec<String> = file
                .layer_names()
                .iter()
                .map(|layer| ogr_layer_summary(layer, file.read_layer(layer)))
                .collect();
            Ok(summaries.join("\n"))
        }
        (Some("sqlite" | "db" | "spatialite"), None) => sqlite_info(path),
        (Some("tab" | "mif"), None) => Ok(ogr_layer_summary(stem()?, read_mapinfo(path))),
        (Some("dxf"), None) => {
            let drawing = read_dxf(path).map_err(|e| e.to_string())?;
            let skipped = drawing.skipped_text();
            let summary = ogr_layer_summary("entities", Ok(drawing.layer));
            Ok(match skipped {
                Some(skipped) => format!("{summary}not read: {skipped}\n"),
                None => summary,
            })
        }
        (Some("kml" | "kmz"), None) => {
            let file = read_kml(path).map_err(|e| e.to_string())?;
            let summaries: Vec<String> = file
                .layer_names()
                .iter()
                .map(|name| {
                    let layer = match file.read_layer(name) {
                        Ok(layer) => layer,
                        Err(error) => return format!("layer: {name}\nerror: {error}\n"),
                    };
                    let geometries = layer
                        .features
                        .features
                        .iter()
                        .filter_map(|feature| feature.geometry.as_ref());
                    let fields = layer
                        .fields
                        .iter()
                        .map(|(field, kind)| (field.as_str(), kind.ogr_name()));
                    // gdal's LIBKML driver gives every layer the unknown geometry type, which ogrinfo names Geometry
                    summary_text(
                        &layer.name,
                        "Geometry",
                        layer.features.features.len() as u64,
                        geometries_extent(geometries),
                        Some(Crs::wgs84().to_string()),
                        fields,
                    )
                })
                .collect();
            Ok(summaries.join("\n"))
        }
        (Some("pbf"), None) => {
            let file = read_osm(path).map_err(|e| e.to_string())?;
            let summaries: Vec<String> = OsmLayer::ALL
                .into_iter()
                .map(|layer| {
                    summary_text(
                        layer.name(),
                        layer.ogr_geometry_type(),
                        file.layer(layer).features.len() as u64,
                        file.extent,
                        Some(Crs::wgs84().to_string()),
                        layer.ogr_field_types(),
                    )
                })
                .collect();
            Ok(summaries.join("\n"))
        }
        (Some("fgb"), None) => {
            let source = FlatgeobufSrc::open_path(path, None).map_err(|e| e.to_string())?;
            let fields = source.ogr_field_types().map_err(|e| e.to_string())?;
            Ok(summary_text(
                source.layer(),
                source.ogr_geometry_type(),
                source.features_count(),
                source.extent(),
                Some(source.crs().to_string()),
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
                Some(source.crs().to_string()),
                fields,
            ))
        }
        (Some("vrt"), None) => vrt_info(path),
        (Some("jp2" | "j2k"), None) => jp2_info(path),
        (Some("tif" | "tiff"), None) => cog_info(path),
        (Some("safe"), None) if is_sentinel2_product(path) => sentinel2_info(path),
        (Some("safe"), None) => sentinel1_info(path),
        (Some("til"), None) => scene_info(SceneProduct::Til(path.to_path_buf())),
        (Some("xml"), None) => scene_info(SceneProduct::Dimap(path.to_path_buf())),
        _ => match RasterFileFormat::detect(path).map_err(|e| e.to_string())? {
            Some(format) => raster_file_info(path, format),
            None => cog_info(path),
        },
    }
}
