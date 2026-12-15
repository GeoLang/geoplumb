use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use geoplumb::caps::ValueKind;
use geoplumb::elements::cog::open_local_tiff;
use geoplumb::elements::rpc::{RpcSceneFile, RpcSource, SceneFormat, rpc_coefficients};
#[cfg(feature = "geoparquet")]
use geoplumb::elements::write_geoparquet;
use geoplumb::elements::{write_flatgeobuf, write_geopackage, write_kml};
use geoplumb::encode::png_overview;
use geoplumb::export::{ImageFormat, TiffLayout, TiffOptions, encoded_image, write_geotiff};
use geoplumb::resample::Kernel;
use geoplumb::tile::XyzTile;
use geoplumb::{Caps, Crs, Engine, NodeId, Source, TimeInterval, VectorChunk, WindowReq};
use tempfile::NamedTempFile;
use terrano_core::{Compression, Georeferencing, Predictor};
use topoi_core::geojson::{Feature, FeatureCollection, write_geojson_to};

use crate::config::{Config, LayerConfig};
use crate::export::{ExportQuery, Plan, engine_onto_grid, parse_bbox, refuse_vertical_part};
use crate::translate::{
    SourceImage, TranslateQuery, layer_translate, output_size, parse_outsize, parse_source_window,
    projected_window, source_grid,
};
use crate::{
    DEFAULT_CACHE_BYTES, DEFAULT_GPU_CACHE_BYTES, Layer, LayerOutput, MAX_ZOOM, TileError,
    TileFormat, build_layer_graph, encode_tile, open_cuda_graphs, parse_time,
};

#[derive(Clone, Copy)]
enum OutputFormat {
    Tiff,
    Image(ImageFormat),
    Geojson,
    Gpkg,
    Flatgeobuf,
    Geoparquet,
    Kml,
}

#[derive(Clone, Copy)]
enum LayerKind {
    Raster,
    Vector,
}

fn output_format(output: &Path) -> Result<OutputFormat, String> {
    let extension = output
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase);
    match extension.as_deref() {
        Some("tif" | "tiff") => Ok(OutputFormat::Tiff),
        Some("png") => Ok(OutputFormat::Image(ImageFormat::Png)),
        Some("jpg" | "jpeg") => Ok(OutputFormat::Image(ImageFormat::Jpeg)),
        Some("webp") => Ok(OutputFormat::Image(ImageFormat::Webp)),
        Some("geojson") => Ok(OutputFormat::Geojson),
        Some("gpkg") => Ok(OutputFormat::Gpkg),
        Some("fgb") => Ok(OutputFormat::Flatgeobuf),
        Some("parquet") => Ok(OutputFormat::Geoparquet),
        Some("kml") => Ok(OutputFormat::Kml),
        _ => Err(format!(
            "{}: the output is a .tif, .png, .jpg or .webp for a raster layer, or a .geojson, \
             .gpkg, .fgb, .parquet or .kml for a vector layer",
            output.display()
        )),
    }
}

#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum TiffFormat {
    Cog,
    Gtiff,
}

#[derive(clap::Args)]
pub struct TiffArguments {
    #[arg(
        long,
        value_enum,
        help = "for a .tif output, cog (the default) or gtiff, a plain GeoTIFF without overviews"
    )]
    pub format: Option<TiffFormat>,
    #[arg(
        long,
        value_parser = parse_compression,
        help = "none, deflate, lzw or zstd, deflate by default for a cog and none for a gtiff"
    )]
    pub compress: Option<Compression>,
    #[arg(
        long,
        value_parser = parse_predictor,
        help = "1 for none (the default), 2 for horizontal differencing, 3 for floating point"
    )]
    pub predictor: Option<Predictor>,
    #[arg(long, help = "write a gtiff in 256 px tiles instead of strips")]
    pub tiled: bool,
}

fn parse_compression(text: &str) -> Result<Compression, String> {
    match text.to_ascii_lowercase().as_str() {
        "none" => Ok(Compression::None),
        "deflate" => Ok(Compression::Deflate),
        "lzw" => Ok(Compression::Lzw),
        "zstd" => Ok(Compression::Zstd),
        _ => Err(format!("{text} is not none, deflate, lzw or zstd")),
    }
}

fn parse_predictor(text: &str) -> Result<Predictor, String> {
    match text {
        "1" => Ok(Predictor::None),
        "2" => Ok(Predictor::Horizontal),
        "3" => Ok(Predictor::FloatingPoint),
        _ => Err(format!("{text} is not 1, 2 or 3")),
    }
}

fn tiff_options(arguments: &TiffArguments) -> Result<TiffOptions, String> {
    let gtiff = arguments.format == Some(TiffFormat::Gtiff);
    if arguments.tiled && !gtiff {
        return Err("--tiled applies to --format gtiff, a cog is always tiled".into());
    }
    let layout = match (gtiff, arguments.tiled) {
        (false, _) => TiffLayout::Cog,
        (true, true) => TiffLayout::Tiled,
        (true, false) => TiffLayout::Striped,
    };
    let default_compression = match gtiff {
        true => Compression::None,
        false => TiffOptions::DEFLATE_COG.compression,
    };
    Ok(TiffOptions {
        layout,
        compression: arguments.compress.unwrap_or(default_compression),
        predictor: arguments.predictor.unwrap_or(Predictor::None),
    })
}

struct LayerJob {
    engine: Engine,
    node: NodeId,
    plan: Plan,
}

async fn features(job: &LayerJob) -> Result<VectorChunk, String> {
    let bbox = job.plan.grid.bbox();
    let request = WindowReq {
        bbox,
        resolution: job.plan.grid.pixel_size,
        time: job.plan.time,
    };
    let pulled = job
        .engine
        .pull(job.node, request)
        .await
        .and_then(|chunk| chunk.into_vector())
        .map_err(|e| e.to_string())?;
    Ok(pulled.crop_to(&bbox).dissolve())
}

pub(crate) fn read_layer_file(
    layers: &Path,
    layer: &str,
) -> Result<(LayerConfig, Arc<[LayerConfig]>), String> {
    let in_layer_file = |message: String| format!("{}: {message}", layers.display());
    let text = std::fs::read_to_string(layers).map_err(|e| in_layer_file(e.to_string()))?;
    let config = Config::parse(&text).map_err(in_layer_file)?;
    let named = config.layers.iter().find(|l| l.name == layer).cloned();
    let Some(named) = named else {
        let names: Vec<&str> = config.layers.iter().map(|l| l.name.as_str()).collect();
        return Err(in_layer_file(format!(
            "no layer is named {layer}, the file names {}",
            names.join(", ")
        )));
    };
    Ok((named, config.layers.into()))
}

pub struct RunQuery {
    pub bbox: Option<String>,
    pub crs: Option<String>,
    pub resolution: Option<f64>,
    pub t: Option<String>,
    pub resampling: Option<String>,
    pub translate: TranslateQuery,
}

fn translate_window(
    query: &RunQuery,
    engine: &Engine,
    node: NodeId,
    time: Option<TimeInterval>,
) -> Result<Plan, String> {
    let (Some(extent), Caps::Raster(_)) = (engine.extent(node), engine.caps(node)) else {
        return Err(
            "without --crs and --resolution the output is the layer's own raster grid, and \
             this layer has none"
                .into(),
        );
    };
    let image = SourceImage {
        left: extent.min_x,
        top: extent.max_y,
        pixel_size: engine.grid(node).base_resolution,
    };
    let window = match (&query.translate.srcwin, &query.bbox) {
        (Some(srcwin), _) => parse_source_window(srcwin)?,
        (None, Some(bbox)) => projected_window(&parse_bbox(bbox)?, &image),
        (None, None) => projected_window(&extent, &image),
    };
    let outsize = query
        .translate
        .outsize
        .as_deref()
        .map(parse_outsize)
        .transpose()?;
    let grid = source_grid(&image, &window, output_size(&window, outsize)?)?;
    Ok(Plan {
        crs: engine.caps(node).crs().clone(),
        grid,
        time,
        resampling: query.resampling.as_deref().map(str::parse).transpose()?,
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

pub async fn write_layer(
    layers: &Path,
    layer: &str,
    query: RunQuery,
    tiff_arguments: TiffArguments,
    output: &Path,
) -> Result<(), String> {
    let format = output_format(output)?;
    let tiff_arguments_given = tiff_arguments.format.is_some()
        || tiff_arguments.compress.is_some()
        || tiff_arguments.predictor.is_some()
        || tiff_arguments.tiled;
    if tiff_arguments_given && !matches!(format, OutputFormat::Tiff) {
        return Err(format!(
            "--format, --compress, --predictor and --tiled apply to a .tif output, not {}",
            output.display()
        ));
    }
    let (layer_config, layer_file) = read_layer_file(layers, layer)?;
    let time = parse_time(query.t.as_deref())?;
    let warp = match (&query.bbox, &query.crs, query.resolution) {
        (Some(bbox), Some(crs), Some(resolution)) => Some(ExportQuery {
            bbox: bbox.clone(),
            crs: crs.clone(),
            resolution,
            t: query.t.clone(),
            resampling: query.resampling.clone(),
        }),
        (_, None, None) => None,
        _ => return Err("--crs and --resolution go together, and with --bbox".into()),
    };
    let probed = warp.is_none() || query.translate.changes_values();

    // opening sources blocks: a stac layer searches its anchor bbox and a cog layer reads a file header
    let (layer_config, layer_file, cuda_graphs, probe) = tokio::task::spawn_blocking(move || {
        let cuda_graphs = open_cuda_graphs(&layer_file, DEFAULT_GPU_CACHE_BYTES)?;
        let probe = match probed {
            true => {
                let layer_graph =
                    build_layer_graph(&layer_config, &layer_file, None, cuda_graphs.as_ref())
                        .map_err(|e| format!("layer {}: {e}", layer_config.name))?;
                let engine = Engine::new(layer_graph.graph, DEFAULT_CACHE_BYTES)
                    .map_err(|e| e.to_string())?;
                Some((engine, layer_graph.node))
            }
            false => None,
        };
        Ok::<_, String>((layer_config, layer_file, cuda_graphs, probe))
    })
    .await
    .map_err(|e| e.to_string())??;

    let (translate, own_plan) = match &probe {
        Some((engine, node)) => {
            let translate = match query.translate.changes_values() {
                true => Some(layer_translate(&query.translate, engine, *node, time).await?),
                false => None,
            };
            let own_plan = match warp {
                Some(_) => None,
                None => Some(translate_window(&query, engine, *node, time)?),
            };
            (translate, own_plan)
        }
        None => (None, None),
    };
    drop(probe);

    let job = tokio::task::spawn_blocking(move || {
        let mut layer_graph =
            build_layer_graph(&layer_config, &layer_file, None, cuda_graphs.as_ref())
                .map_err(|e| format!("layer {}: {e}", layer_config.name))?;
        let plan = match (own_plan, warp) {
            (Some(plan), _) => plan,
            (None, Some(warp)) => Plan::from_query(&warp, &layer_graph.chain_crs)?,
            (None, None) => unreachable!("a run without --crs probes its layer for a plan"),
        };
        if let Some(translate) = translate {
            layer_graph.node = layer_graph
                .graph
                .add_transform(layer_graph.node, Box::new(translate));
        }
        let (engine, node) = engine_onto_grid(layer_graph, &plan, DEFAULT_CACHE_BYTES)?;
        Ok::<_, String>(LayerJob { engine, node, plan })
    })
    .await
    .map_err(|e| e.to_string())??;

    let layer_kind = match job.engine.caps(job.node) {
        Caps::Raster(_) => LayerKind::Raster,
        Caps::Vector(_) => LayerKind::Vector,
        Caps::PointCloud(_) | Caps::Tensor(_) => {
            return Err(format!(
                "layer {layer} ends in neither a raster nor features"
            ));
        }
    };
    if let (LayerKind::Raster, Some(crs)) = (layer_kind, &query.crs) {
        refuse_vertical_part(crs)?;
    }
    let directory = output
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut file = NamedTempFile::new_in(directory).map_err(|e| {
        format!(
            "no temp file for the output in {}: {e}",
            directory.display()
        )
    })?;
    let mut aux_xml = None;
    match (layer_kind, format) {
        (LayerKind::Raster, OutputFormat::Tiff) => {
            let options = tiff_options(&tiff_arguments)?;
            let LayerJob { engine, node, plan } = job;
            let written =
                write_geotiff(Arc::new(engine), node, plan.grid, plan.time, options, file)
                    .await
                    .map_err(|e| e.to_string())?;
            file = written.tiff;
            aux_xml = written.aux_xml;
        }
        (LayerKind::Raster, OutputFormat::Image(image_format)) => {
            let encoded = encoded_image(
                &job.engine,
                job.node,
                job.plan.grid,
                job.plan.time,
                image_format,
            )
            .await
            .map_err(|e| e.to_string())?;
            file.write_all(&encoded.image)
                .map_err(|e| format!("{}: {e}", file.path().display()))?;
            aux_xml = Some(encoded.aux_xml);
        }
        (LayerKind::Vector, OutputFormat::Geojson) => {
            if job.plan.crs != Crs::wgs84() {
                return Err(format!(
                    "geojson coordinates are lon/lat (rfc 7946), so a .geojson output takes \
                     --crs EPSG:4326, not {}",
                    job.plan.crs
                ));
            }
            let collection = FeatureCollection {
                features: features(&job)
                    .await?
                    .features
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
        (LayerKind::Vector, OutputFormat::Gpkg) => {
            let chunk = features(&job).await?;
            // sqlite rolls back a failed write to an existing geopackage
            if output.exists() {
                return write_geopackage(output, layer, &chunk.features, &job.plan.crs)
                    .map_err(|e| e.to_string());
            }
            write_geopackage(file.path(), layer, &chunk.features, &job.plan.crs)
                .map_err(|e| e.to_string())?;
        }
        (LayerKind::Vector, OutputFormat::Flatgeobuf) => {
            let chunk = features(&job).await?;
            write_flatgeobuf(file.as_file_mut(), layer, &chunk.features, &job.plan.crs)
                .map_err(|e| e.to_string())?;
        }
        #[cfg(not(feature = "geoparquet"))]
        (LayerKind::Vector, OutputFormat::Geoparquet) => {
            return Err(crate::config::GEOPARQUET_NOT_BUILT.into());
        }
        #[cfg(feature = "geoparquet")]
        (LayerKind::Vector, OutputFormat::Geoparquet) => {
            let chunk = features(&job).await?;
            write_geoparquet(file.path(), &chunk.features, &job.plan.crs)
                .map_err(|e| e.to_string())?;
        }
        (LayerKind::Vector, OutputFormat::Kml) => {
            if job.plan.crs != Crs::wgs84() {
                return Err(format!(
                    "kml coordinates are lon/lat, so a .kml output takes --crs EPSG:4326, not {}",
                    job.plan.crs
                ));
            }
            let chunk = features(&job).await?;
            write_kml(file.as_file_mut(), layer, &chunk.features).map_err(|e| e.to_string())?;
        }
        (
            LayerKind::Raster,
            OutputFormat::Geojson
            | OutputFormat::Gpkg
            | OutputFormat::Flatgeobuf
            | OutputFormat::Geoparquet
            | OutputFormat::Kml,
        ) => {
            return Err(format!(
                "layer {layer} is a raster layer, its output is a .tif, .png, .jpg or .webp"
            ));
        }
        (LayerKind::Vector, OutputFormat::Tiff | OutputFormat::Image(_)) => {
            return Err(format!(
                "layer {layer} is a vector layer, its output is a .geojson, a .gpkg, a .fgb, a .parquet or a .kml"
            ));
        }
    }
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

pub struct PyramidQuery {
    pub bbox: String,
    pub min_zoom: u8,
    pub max_zoom: u8,
    pub t: Option<String>,
}

fn tile_path(output: &Path, tile: XyzTile, extension: &str) -> PathBuf {
    output
        .join(tile.z.to_string())
        .join(tile.x.to_string())
        .join(format!("{}.{extension}", tile.y))
}

fn overview_tile(
    output: &Path,
    tile: XyzTile,
    zoom_above: &HashSet<XyzTile>,
    value_kind: ValueKind,
) -> Result<Vec<u8>, String> {
    let mut children: [[Option<Vec<u8>>; 2]; 2] = Default::default();
    for (down, row) in children.iter_mut().enumerate() {
        for (right, child) in row.iter_mut().enumerate() {
            let child_tile = XyzTile {
                z: tile.z + 1,
                x: 2 * tile.x + right as u32,
                y: 2 * tile.y + down as u32,
            };
            if !zoom_above.contains(&child_tile) {
                continue;
            }
            let path = tile_path(output, child_tile, "png");
            *child = Some(std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?);
        }
    }
    png_overview(&children, value_kind)
        .map_err(|e| format!("tile {}/{}/{}: {e}", tile.z, tile.x, tile.y))
}

pub async fn write_pyramid(
    layers: &Path,
    layer: &str,
    query: PyramidQuery,
    output: &Path,
) -> Result<usize, String> {
    let lonlat = parse_bbox(&query.bbox)?;
    if query.min_zoom > query.max_zoom || query.max_zoom > MAX_ZOOM {
        return Err(format!(
            "zooms {} to {} are not a range within 0 to {MAX_ZOOM}",
            query.min_zoom, query.max_zoom
        ));
    }
    let time = parse_time(query.t.as_deref())?;
    let (layer_config, layer_file) = read_layer_file(layers, layer)?;
    // opening sources blocks: a stac layer searches its anchor bbox and a cog layer reads a file header
    let served = tokio::task::spawn_blocking(move || {
        let name = layer_config.name.clone();
        let cuda_graphs = open_cuda_graphs(&layer_file, DEFAULT_GPU_CACHE_BYTES)?;
        Layer::build(
            layer_config,
            layer_file,
            DEFAULT_CACHE_BYTES,
            None,
            cuda_graphs,
        )
        .map_err(|e| format!("layer {name}: {e}"))
    })
    .await
    .map_err(|e| e.to_string())??;
    let (format, extension) = match served.output {
        LayerOutput::Raster { .. } => (TileFormat::Png, "png"),
        LayerOutput::Vector => (TileFormat::Mvt, "mvt"),
    };
    let overview_value_kind = match served.engine.caps(served.node) {
        Caps::Raster(raster) => Some(raster.value_kinds.band(0)),
        _ => None,
    };
    let mut written = 0;
    let mut zoom_above = HashSet::new();
    for z in (query.min_zoom..=query.max_zoom).rev() {
        let mut zoom_tiles = HashSet::new();
        for tile in XyzTile::covering(z, &lonlat) {
            let bytes = match overview_value_kind {
                Some(value_kind) if z < query.max_zoom => {
                    overview_tile(output, tile, &zoom_above, value_kind)?
                }
                _ => {
                    encode_tile(&served, tile, time, format)
                        .await
                        .map_err(|e| match e {
                            TileError::WrongFormat(message) => message,
                            TileError::Engine(e) => format!("tile {z}/{}/{}: {e}", tile.x, tile.y),
                        })?
                        .1
                }
            };
            let path = tile_path(output, tile, extension);
            let directory = path.parent().expect("a tile path ends in z/x/y");
            std::fs::create_dir_all(directory)
                .map_err(|e| format!("{}: {e}", directory.display()))?;
            std::fs::write(&path, bytes).map_err(|e| format!("{}: {e}", path.display()))?;
            zoom_tiles.insert(tile);
        }
        written += zoom_tiles.len();
        zoom_above = zoom_tiles;
    }
    Ok(written)
}

fn wgs84_rpc_source(path: &Path, format: SceneFormat) -> Result<RpcSource, String> {
    let file = RpcSceneFile {
        path: path.to_path_buf(),
        format,
        value_kinds: ValueKind::Continuous.into(),
        nodata: None,
        continuous_kernel: Kernel::Bilinear,
        toa_reflectance: false,
        crs: Crs::wgs84(),
    };
    // gdalwarp -rpc with no -t_srs and no RPC_HEIGHT warps to EPSG:4326
    RpcSource::open(file, None).map_err(|e| e.to_string())
}

fn rpc_grid(source: &RpcSource) -> String {
    let resolution = source.grid().base_resolution;
    let extent = source.extent().expect("rpc sources have an extent");
    format!(
        "rpc grid: {} x {} in EPSG:4326 at height {}, geotransform: {}, {resolution}, 0, {}, 0, {}",
        (extent.width() / resolution).round(),
        (extent.height() / resolution).round(),
        source.height(),
        extent.min_x,
        extent.max_y,
        -resolution
    )
}

fn overview_lines(sizes: impl ExactSizeIterator<Item = (usize, usize)>) -> Vec<String> {
    if sizes.len() == 0 {
        return vec!["overviews: none".to_string()];
    }
    std::iter::once("overviews:".to_string())
        .chain(sizes.map(|(width, height)| format!("- {width} x {height}")))
        .collect()
}

pub fn scene_info(path: &Path, format: SceneFormat) -> Result<String, String> {
    let source = wgs84_rpc_source(path, format)?;
    let image = source.image();
    let (base, overviews) = image
        .levels()
        .split_first()
        .expect("scene images have a base level");
    let sample_format = image.sample_format();
    let mut lines = vec![
        format!("size: {} x {}", base.width, base.height),
        format!("bands: {}", image.bands()),
        format!("sample format: {}", sample_format.name()),
        format!("bits: {}", sample_format.bits()),
        "tiles:".to_string(),
    ];
    lines.extend(image.tiles().iter().map(|tile| {
        format!(
            "- {} at column {}, row {}, {} x {}, bands {} to {}",
            tile.path.display(),
            tile.column,
            tile.row,
            tile.columns,
            tile.rows,
            tile.first_band + 1,
            tile.first_band + tile.bands()
        )
    }));
    lines.extend(overview_lines(
        overviews.iter().map(|level| (level.width, level.height)),
    ));
    lines.push(rpc_grid(&source));
    Ok(lines.join("\n") + "\n")
}

pub fn cog_info(path: &Path) -> Result<String, String> {
    let in_file = |message: String| format!("{}: {message}", path.display());
    let (reader, pam) = open_local_tiff(path).map_err(|e| in_file(e.to_string()))?;
    let reader = pam.georeference(reader);
    let (base, overviews) = reader
        .levels()
        .split_first()
        .expect("CogReader::open fails on a tiff with no image");
    let format = base.sample_format();
    let crs = match (pam.crs, reader.geo_keys().keys.is_empty()) {
        (Some(crs), _) => crs.to_string(),
        (None, true) => "none".to_string(),
        (None, false) => Crs::from_geo_keys(reader.geo_keys())
            .map_err(|e| in_file(e.to_string()))?
            .to_string(),
    };
    let georeferencing = match reader.georeferencing() {
        Georeferencing::Grid(meta) => vec![format!(
            "geotransform: {}, {}, 0, {}, 0, {}",
            meta.origin_x, meta.pixel_width, meta.origin_y, -meta.pixel_height
        )],
        Georeferencing::Rotated(
            [
                origin_x,
                pixel_width,
                row_rotation,
                origin_y,
                column_rotation,
                pixel_height,
            ],
        ) => {
            vec![format!(
                "geotransform: {origin_x}, {pixel_width}, {row_rotation}, {origin_y}, {column_rotation}, {pixel_height}"
            )]
        }
        Georeferencing::Tiepoints(tiepoints) => vec![
            "geotransform: none".to_string(),
            format!("ground control points: {}", tiepoints.len()),
        ],
        Georeferencing::Rpc | Georeferencing::Missing => {
            let has_rpcs = rpc_coefficients(path, &reader)
                .map_err(|e| e.to_string())?
                .is_some();
            match has_rpcs {
                true => vec![
                    "geotransform: none".to_string(),
                    "rpc: yes".to_string(),
                    rpc_grid(&wgs84_rpc_source(path, SceneFormat::GeoTiff)?),
                ],
                false => vec!["geotransform: none".to_string()],
            }
        }
    };
    // tiff compression and predictor tag values
    let compression = match base.compression() {
        1 => "none".to_string(),
        2 => "ccitt rle".to_string(),
        3 => "ccitt group 3".to_string(),
        4 => "ccitt group 4".to_string(),
        5 => "lzw".to_string(),
        7 => "jpeg".to_string(),
        8 => "deflate".to_string(),
        32773 => "packbits".to_string(),
        34887 => "lerc".to_string(),
        34925 => "lzma".to_string(),
        50000 => "zstd".to_string(),
        50001 => "webp".to_string(),
        other => format!("tiff code {other}"),
    };
    let predictor = match base.predictor() {
        1 => "none".to_string(),
        2 => "horizontal".to_string(),
        3 => "floating point".to_string(),
        other => format!("tiff code {other}"),
    };
    // gdal takes the tiff's GDAL_NODATA before the first band's in the .aux.xml
    let nodata = match base.nodata().or(pam.nodata.first().copied().flatten()) {
        Some(value) => value.to_string(),
        None => "none".to_string(),
    };
    let mut lines = vec![
        format!("size: {} x {}", base.width, base.height),
        format!("bands: {}", base.samples),
        format!("sample format: {}", format.name()),
        format!("bits: {}", format.bits()),
        format!("crs: {crs}"),
    ];
    lines.extend(georeferencing);
    lines.extend([
        format!("compression: {compression}"),
        format!("predictor: {predictor}"),
        format!("nodata: {nodata}"),
    ]);
    lines.extend(overview_lines(
        overviews.iter().map(|level| (level.width, level.height)),
    ));
    Ok(lines.join("\n") + "\n")
}
