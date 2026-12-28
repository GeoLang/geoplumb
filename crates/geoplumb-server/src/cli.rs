use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;

use geoplumb::caps::{ValueKind, format_label};
use geoplumb::elements::cog::open_local_tiff;
use geoplumb::elements::rpc::rpc_coefficients;
use geoplumb::elements::sensor_ortho::{SceneGrid, SceneProduct, SensorSceneOptions, SensorSource};
use geoplumb::elements::sentinel1::{
    Backscatter, ProductLocation, Sentinel1Bands, Sentinel1Product, Sentinel1Scene,
};
use geoplumb::elements::write_jp2;
use geoplumb::elements::{
    TilesetContent, TilesetDescription, write_mbtiles, write_netcdf, write_pmtiles, write_zarr,
};
use geoplumb::encode::png_overview;
use geoplumb::export::{GeoreferencedGrid, TiffLayout, TiffOptions, encoded_image, write_geotiff};
use geoplumb::resample::Kernel;
use geoplumb::tile::XyzTile;
use geoplumb::{Caps, Crs, Engine, NodeId, Source, TimeInterval, VectorChunk, WindowReq};
use terrano_core::{Compression, Georeferencing, Predictor};

use crate::config::{Config, LayerConfig};
use crate::export::{ExportQuery, Plan, engine_onto_grid, parse_bbox, refuse_vertical_part};
use crate::info::geotransform_line;
use crate::mvt::{LayerStatistics, encoded_tile, tile_layer};
use crate::output::{
    OutputFormat, VectorFormat, output_directory, output_format, replace_output, replace_zarr,
    temporary_output, temporary_zarr, write_vector_output,
};
use crate::translate::{
    SourceImage, TranslateQuery, bbox_in_cells, layer_translate, output_size, parse_outsize,
    parse_source_window, projected_window, source_grid,
};
use crate::{
    DEFAULT_CACHE_BYTES, DEFAULT_GPU_CACHE_BYTES, Layer, LayerGraph, LayerOutput, MAX_ZOOM,
    TileError, TileFormat, build_layer_graph, encode_tile, open_cuda_graphs, parse_time,
};

#[derive(Clone, Copy)]
enum LayerKind {
    Raster,
    Vector,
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
    cell_geotransform: Option<[f64; 6]>,
}

impl LayerJob {
    fn output_grid(&self) -> GeoreferencedGrid {
        match &self.cell_geotransform {
            Some(geotransform) => GeoreferencedGrid::of_stored_cells(self.plan.grid, geotransform),
            None => self.plan.grid.into(),
        }
    }
}

fn read_stored_cells(layer_graph: &mut LayerGraph) -> Option<[f64; 6]> {
    let cells = layer_graph.graph.stored_cells(layer_graph.node)?;
    layer_graph.node = layer_graph.graph.add_shared_source(cells.source);
    Some(cells.geotransform)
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
    pub rfc7946: bool,
}

struct LayerProbe {
    engine: Engine,
    node: NodeId,
    cell_geotransform: Option<[f64; 6]>,
}

fn translate_window(
    query: &RunQuery,
    LayerProbe {
        engine,
        node,
        cell_geotransform,
    }: &LayerProbe,
    time: Option<TimeInterval>,
) -> Result<Plan, String> {
    let node = *node;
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
        (None, Some(bbox)) => {
            let bbox = parse_bbox(bbox)?;
            let bbox = match cell_geotransform {
                Some(geotransform) => bbox_in_cells(&bbox, geotransform)?,
                None => bbox,
            };
            projected_window(&bbox, &image)
        }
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

pub async fn write_layer(
    layers: &Path,
    layer: &str,
    query: RunQuery,
    tiff_arguments: TiffArguments,
    output: &Path,
) -> Result<(), String> {
    let format = match (output_format(output)?, query.rfc7946) {
        (format, false) => format,
        (OutputFormat::Vector(VectorFormat::Geojson), true) => {
            OutputFormat::Vector(VectorFormat::Rfc7946Geojson)
        }
        (_, true) => {
            return Err(format!(
                "--rfc7946 applies to a .geojson output, not {}",
                output.display()
            ));
        }
    };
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
    let on_own_grid = warp.is_none();
    let probed = on_own_grid || query.translate.changes_values();

    // opening sources blocks: a stac layer searches its anchor bbox and a cog layer reads a file header
    let (layer_config, layer_file, cuda_graphs, probe) = tokio::task::spawn_blocking(move || {
        let cuda_graphs = open_cuda_graphs(&layer_file, DEFAULT_GPU_CACHE_BYTES)?;
        let probe = match probed {
            true => {
                let mut layer_graph =
                    build_layer_graph(&layer_config, &layer_file, None, cuda_graphs.as_ref())
                        .map_err(|e| format!("layer {}: {e}", layer_config.name))?;
                let cell_geotransform = match on_own_grid {
                    true => read_stored_cells(&mut layer_graph),
                    false => None,
                };
                let engine = Engine::new(layer_graph.graph, DEFAULT_CACHE_BYTES)
                    .map_err(|e| e.to_string())?;
                Some(LayerProbe {
                    engine,
                    node: layer_graph.node,
                    cell_geotransform,
                })
            }
            false => None,
        };
        Ok::<_, String>((layer_config, layer_file, cuda_graphs, probe))
    })
    .await
    .map_err(|e| e.to_string())??;

    let (translate, own_plan) = match &probe {
        Some(probe) => {
            let translate = match query.translate.changes_values() {
                true => {
                    Some(layer_translate(&query.translate, &probe.engine, probe.node, time).await?)
                }
                false => None,
            };
            let own_plan = match warp {
                Some(_) => None,
                None => Some(translate_window(&query, probe, time)?),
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
        let cell_geotransform = match on_own_grid {
            true => read_stored_cells(&mut layer_graph),
            false => None,
        };
        if let Some(translate) = translate {
            layer_graph.node = layer_graph
                .graph
                .add_transform(layer_graph.node, Box::new(translate));
        }
        let (engine, node) = engine_onto_grid(layer_graph, &plan, DEFAULT_CACHE_BYTES)?;
        Ok::<_, String>(LayerJob {
            engine,
            node,
            plan,
            cell_geotransform,
        })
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
    match (layer_kind, format) {
        (LayerKind::Raster, OutputFormat::Tiff) => {
            let options = tiff_options(&tiff_arguments)?;
            let file = temporary_output(output)?;
            let grid = job.output_grid();
            let written = write_geotiff(
                Arc::new(job.engine),
                job.node,
                grid,
                job.plan.time,
                options,
                file,
            )
            .await
            .map_err(|e| e.to_string())?;
            replace_output(output, written.tiff, written.aux_xml)
        }
        (LayerKind::Raster, OutputFormat::Image(image_format)) => {
            let mut file = temporary_output(output)?;
            let encoded = encoded_image(
                &job.engine,
                job.node,
                job.output_grid(),
                job.plan.time,
                image_format,
            )
            .await
            .map_err(|e| e.to_string())?;
            file.write_all(&encoded.image)
                .map_err(|e| format!("{}: {e}", file.path().display()))?;
            replace_output(output, file, Some(encoded.aux_xml))
        }
        (LayerKind::Raster, OutputFormat::Netcdf) => {
            let mut file = temporary_output(output)?;
            let grid = job.output_grid();
            write_netcdf(&job.engine, job.node, grid, job.plan.time, &mut file)
                .await
                .map_err(|e| e.to_string())?;
            replace_output(output, file, None)
        }
        (LayerKind::Raster, OutputFormat::Jp2) => {
            let file = temporary_output(output)?;
            let grid = job.output_grid();
            let aux_xml = write_jp2(&job.engine, job.node, grid, job.plan.time, file.path())
                .await
                .map_err(|e| e.to_string())?;
            replace_output(output, file, aux_xml)
        }
        (LayerKind::Raster, OutputFormat::Zarr) => {
            let written = temporary_zarr(output)?;
            let grid = job.output_grid();
            write_zarr(&job.engine, job.node, grid, job.plan.time, &written.store)
                .await
                .map_err(|e| e.to_string())?;
            replace_zarr(output, written)
        }
        (LayerKind::Vector, OutputFormat::Vector(vector_format)) => {
            vector_format.check_crs(&job.plan.crs)?;
            let chunk = features(&job).await?;
            let features = chunk.features;
            write_vector_output(output, vector_format, layer, features, &job.plan.crs).await
        }
        (LayerKind::Raster, OutputFormat::Vector(_)) => Err(format!(
            "layer {layer} is a raster layer, its output is a .tif, .nc, .zarr, .jp2, .png, .jpg or .webp"
        )),
        (LayerKind::Vector, _) => Err(format!(
            "layer {layer} is a vector layer, its output is a .geojson, a .gpkg, a .shp, \
             a .fgb, a .parquet, a .kml or PG:<connection>"
        )),
    }
}

#[derive(Clone, Copy)]
pub struct Shard {
    index: u32,
    count: u32,
}

impl FromStr for Shard {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        text.split_once('/')
            .and_then(|(index, count)| {
                Some(Self {
                    index: index.parse().ok()?,
                    count: count.parse().ok()?,
                })
            })
            .filter(|shard| shard.index < shard.count)
            .ok_or_else(|| format!("{text} is not <i>/<n> with i from 0 to n - 1, like 0/4"))
    }
}

#[derive(Clone, Copy)]
pub enum PyramidPart {
    Shard(Shard),
    Overviews,
}

pub struct PyramidQuery {
    pub bbox: String,
    pub min_zoom: u8,
    pub max_zoom: u8,
    pub t: Option<String>,
    pub part: PyramidPart,
}

#[derive(Clone, Copy)]
enum TileArchive {
    Mbtiles,
    Pmtiles,
}

fn tile_archive(output: &Path) -> Option<TileArchive> {
    let extension = output.extension()?.to_str()?.to_ascii_lowercase();
    match extension.as_str() {
        "mbtiles" => Some(TileArchive::Mbtiles),
        "pmtiles" => Some(TileArchive::Pmtiles),
        _ => None,
    }
}

fn write_tile_archive(
    output: &Path,
    archive: TileArchive,
    description: &TilesetDescription,
    tiles: &[XyzTile],
    tile_directory: &Path,
) -> Result<(), String> {
    let extension = match description.content {
        TilesetContent::Png => "png",
        TilesetContent::Mvt { .. } => "mvt",
    };
    let read_tile = |tile: XyzTile| {
        let path = tile_path(tile_directory, tile, extension);
        std::fs::read(&path).map_err(|e| geoplumb::Error::Write(format!("{}: {e}", path.display())))
    };
    let mut file = temporary_output(output)?;
    match archive {
        TileArchive::Mbtiles => write_mbtiles(file.path(), description, tiles, read_tile),
        TileArchive::Pmtiles => write_pmtiles(file.as_file_mut(), description, tiles, read_tile),
    }
    .map_err(|e| e.to_string())?;
    replace_output(output, file, None)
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
    covering: &HashSet<XyzTile>,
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
            if !covering.contains(&child_tile) {
                continue;
            }
            let path = tile_path(output, child_tile, "png");
            let XyzTile { z, x, y } = child_tile;
            *child = Some(
                std::fs::read(&path)
                    .map_err(|e| format!("tile {z}/{x}/{y}: {}: {e}", path.display()))?,
            );
        }
    }
    png_overview(&children, value_kind)
        .map_err(|e| format!("tile {}/{}/{}: {e}", tile.z, tile.x, tile.y))
}

// 4 cores wrote a pyramid of three chained neighbourhood ops in 3.6 s with 2 GiB and in 19.6 s with 256 MiB
const PYRAMID_CACHE_BYTES: usize = 2 << 30;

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
    let archive = tile_archive(output);
    let whole = matches!(query.part, PyramidPart::Shard(shard) if shard.count == 1);
    if archive.is_some() && !whole {
        return Err(format!(
            "--shard and --overviews-only write tiles under a directory, and {} is one file",
            output.display()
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
            PYRAMID_CACHE_BYTES,
            None,
            cuda_graphs,
        )
        .map_err(|e| format!("layer {name}: {e}"))
    })
    .await
    .map_err(|e| e.to_string())??;
    let extension = match served.output {
        LayerOutput::Raster { .. } => "png",
        LayerOutput::Vector => "mvt",
    };
    let overview_value_kind = match served.engine.caps(served.node) {
        Caps::Raster(raster) => Some(raster.value_kinds.band(0)),
        _ => None,
    };
    let one_zoom = query.min_zoom == query.max_zoom;
    match (query.part, overview_value_kind) {
        (PyramidPart::Shard(_), Some(_)) if !whole && !one_zoom => {
            return Err(format!(
                "--shard on raster layer {layer} writes --max-zoom alone: run every shard with \
                 --min-zoom {max_zoom}, then once --min-zoom {} --overviews-only in place of --shard, \
                 which builds the zooms below from their tiles",
                query.min_zoom,
                max_zoom = query.max_zoom
            ));
        }
        (PyramidPart::Overviews, None) => {
            return Err(format!(
                "--overviews-only applies to a raster layer, and the zooms of vector layer {layer} \
                 are not built from each other"
            ));
        }
        (PyramidPart::Overviews, Some(_)) if one_zoom => {
            return Err("--overviews-only needs --min-zoom below --max-zoom".into());
        }
        _ => {}
    }
    let scratch = match archive {
        Some(_) => Some(
            tempfile::tempdir_in(output_directory(output))
                .map_err(|e| format!("{}: no temp directory: {e}", output.display()))?,
        ),
        None => None,
    };
    let tile_directory = scratch.as_ref().map_or(output, |scratch| scratch.path());
    let tiles_in_order: Vec<XyzTile> = (query.min_zoom..=query.max_zoom)
        .rev()
        .flat_map(|z| XyzTile::covering(z, &lonlat))
        .collect();
    let covering: HashSet<XyzTile> = tiles_in_order.iter().copied().collect();
    let written: Vec<XyzTile> = match query.part {
        PyramidPart::Shard(Shard { index, count }) if overview_value_kind.is_some() => {
            let boundary =
                |part: u64| (tiles_in_order.len() as u64 * part / u64::from(count)) as usize;
            // neighbouring tiles share source chunks, with every n-th tile 4 shards were only 1.1 times as fast as one process
            tiles_in_order[boundary(index.into())..boundary(u64::from(index) + 1)].to_vec()
        }
        PyramidPart::Shard(shard) => tiles_in_order
            .iter()
            .copied()
            .skip(shard.index as usize)
            .step_by(shard.count as usize)
            .collect(),
        PyramidPart::Overviews => tiles_in_order
            .iter()
            .copied()
            .filter(|tile| tile.z < query.max_zoom)
            .collect(),
    };
    let mut statistics = LayerStatistics::default();
    for &tile in &written {
        let in_tile = |message: String| format!("tile {}/{}/{}: {message}", tile.z, tile.x, tile.y);
        let bytes = match overview_value_kind {
            Some(value_kind) if tile.z < query.max_zoom => {
                overview_tile(tile_directory, tile, &covering, value_kind)?
            }
            Some(_) => {
                encode_tile(&served, tile, time, TileFormat::Png)
                    .await
                    .map_err(|e| match e {
                        TileError::WrongFormat(message) => message,
                        TileError::Engine(e) => in_tile(e.to_string()),
                    })?
                    .1
            }
            None => {
                let mvt_layer = tile_layer(&served, tile, time)
                    .await
                    .map_err(|e| in_tile(e.to_string()))?;
                statistics.add(&mvt_layer);
                encoded_tile(mvt_layer, tile)
            }
        };
        let path = tile_path(tile_directory, tile, extension);
        let directory = path.parent().expect("a tile path ends in z/x/y");
        std::fs::create_dir_all(directory).map_err(|e| format!("{}: {e}", directory.display()))?;
        std::fs::write(&path, bytes).map_err(|e| format!("{}: {e}", path.display()))?;
    }
    if let Some(archive) = archive {
        let description = TilesetDescription {
            name: layer.to_string(),
            lonlat,
            min_zoom: query.min_zoom,
            max_zoom: query.max_zoom,
            content: match overview_value_kind {
                Some(_) => TilesetContent::Png,
                None => statistics.tileset_content(layer, query.min_zoom, query.max_zoom),
            },
        };
        write_tile_archive(
            output,
            archive,
            &description,
            &tiles_in_order,
            tile_directory,
        )?;
    }
    Ok(written.len())
}

fn wgs84_scene_source(product: SceneProduct) -> Result<SensorSource, String> {
    let options = SensorSceneOptions {
        product,
        value_kinds: ValueKind::Continuous.into(),
        nodata: None,
        continuous_kernel: Kernel::Bilinear,
        toa_reflectance: false,
        crs: Crs::wgs84(),
        grid: SceneGrid::Suggested,
    };
    // gdalwarp -rpc with no -t_srs and no RPC_HEIGHT warps to EPSG:4326
    SensorSource::open(options, None).map_err(|e| e.to_string())
}

fn grid_line(name: &str, source: &SensorSource) -> String {
    let resolution = source.grid().base_resolution;
    let extent = source.extent().expect("scene sources have an extent");
    format!(
        "{name}: {} x {} in EPSG:4326 at height {}, geotransform: {}, {resolution}, 0, {}, 0, {}",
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

pub fn sentinel1_info(directory: &Path) -> Result<String, String> {
    let location = ProductLocation::Directory(directory.to_path_buf());
    let product = Sentinel1Product::open(&location).map_err(|e| e.to_string())?;
    let polarisations: Vec<&str> = product
        .polarisations
        .iter()
        .map(|polarisation| polarisation.name())
        .collect();
    let lines = [
        format!("mode: {}", product.mode),
        format!("pass: {}", product.pass),
        format!("first line: {}", product.first_line_time),
        format!("processor: IPF {}", product.processor_version),
        format!("polarisations: {}", polarisations.join(", ")),
        format!(
            "thermal noise: {}",
            match product.noise_removed {
                true => "removed",
                false => "not removed",
            }
        ),
    ];
    let bands = Sentinel1Bands {
        polarisations: product.polarisations,
        backscatter: Backscatter::Sigma0,
        remove_noise: true,
    };
    let image = scene_info(SceneProduct::Sentinel1(Sentinel1Scene {
        location,
        bands,
        orbit: None,
    }))?;
    Ok(lines.join("\n") + "\n" + &image)
}

pub fn scene_info(product: SceneProduct) -> Result<String, String> {
    let grid_name = match product {
        SceneProduct::Sentinel1(_) => "grid",
        SceneProduct::GeoTiff(_) | SceneProduct::Dimap(_) | SceneProduct::Til(_) => "rpc grid",
    };
    let source = wgs84_scene_source(product)?;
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
            tile.location(),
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
    lines.push(grid_line(grid_name, &source));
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
        Georeferencing::Rotated(geotransform) => vec![geotransform_line(geotransform)],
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
                    grid_line(
                        "rpc grid",
                        &wgs84_scene_source(SceneProduct::GeoTiff(path.to_path_buf()))?,
                    ),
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
        format!("sample format: {}", format_label(format)),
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
