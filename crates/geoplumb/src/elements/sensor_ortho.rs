use std::collections::BTreeSet;
use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use futures::future::BoxFuture;
use projicio_core::Coord3d;
use projicio_core::iso19111;
use terrano_core::{Nodata, Raster, TypedBand};

use crate::bands::{PixelOffset, RasterBands, mosaicked, narrowed_raster};
use crate::caps::{
    BandDtypes, BandKinds, CapsPattern, CapsSet, Constraint, Crs, Dtype, FieldMask, RasterPattern,
    ResRange, SetField, ValueKind,
};
use crate::chunk::{Chunk, RasterChunk};
use crate::element::{Source, Transform};
use crate::elements::cog::open_local_tiff;
use crate::elements::dimap::dimap_scene;
use crate::elements::proj_grids::proj_grid_versions;
use crate::elements::reflectance::digital_globe_reflectance_scales;
use crate::elements::reproject::{ImagePixelTransform, converted, suggested_warp_output};
use crate::elements::rpc::{in_file, rpc_coefficients};
use crate::elements::scene_image::{ImageFile, LevelSize, SceneImage};
use crate::elements::sensor_heights::{
    Dem, DemGrid, DemOptions, DemWindow, SensorHeights, SourceDemCells, dem_proj_grids,
};
use crate::elements::sentinel1::{Sentinel1Scene, sentinel1_scene};
use crate::elements::til::til_scene;
use crate::error::{Error, Result};
use crate::resample::{Kernel, Resampling, ScaleWindow, kernel_scale, resampled_bands};
use crate::window::{Bbox, DirtyArea, GridSpec, MAX_LEVEL, MIN_LEVEL, WindowReq};

pub trait SensorModel: Send + Sync {
    fn pixel_lines(
        &self,
        points: &[(f64, f64)],
        heights: &SensorHeights,
    ) -> Result<Vec<Option<(f64, f64)>>>;

    fn longitude_latitude(
        &self,
        pixel: f64,
        line: f64,
        heights: &SensorHeights,
    ) -> Result<Option<(f64, f64)>>;

    fn pixel_line(
        &self,
        longitude: f64,
        latitude: f64,
        heights: &SensorHeights,
    ) -> Result<Option<(f64, f64)>> {
        Ok(self.pixel_lines(&[(longitude, latitude)], heights)?[0])
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct LevelRatio {
    pub(crate) column: f64,
    pub(crate) row: f64,
}

impl LevelRatio {
    fn between(level: &LevelSize, base: &LevelSize) -> LevelRatio {
        LevelRatio {
            column: level.width as f64 / base.width as f64,
            row: level.height as f64 / base.height as f64,
        }
    }
}

pub(crate) trait SensorGeometry: Send + Sync {
    fn identity(&self) -> String;

    fn scene_point(&self) -> (f64, f64);

    fn lowest_and_highest_ground(&self) -> (f64, f64);

    // above sea level
    fn lowest_listed_height(&self) -> Option<f64> {
        None
    }

    fn full_size_model(&self, heights: &SensorHeights) -> Result<Box<dyn SensorModel>> {
        let full_size = LevelRatio {
            column: 1.0,
            row: 1.0,
        };
        self.level_model(full_size, heights)
    }

    fn level_model(
        &self,
        ratio: LevelRatio,
        heights: &SensorHeights,
    ) -> Result<Box<dyn SensorModel>>;
}

pub(crate) trait Radiometry: Send + Sync {
    fn identity(&self) -> String;

    fn calibrated(
        &self,
        bands: &[TypedBand],
        window: &SceneWindow,
        ratio: LevelRatio,
    ) -> Result<Vec<TypedBand>>;
}

pub struct SensorImagePixels<'a> {
    pub model: &'a dyn SensorModel,
    pub heights: &'a SensorHeights<'a>,
    pub wgs84_to_output: &'a projicio_core::Transform,
    pub output_to_wgs84: &'a projicio_core::Transform,
}

impl ImagePixelTransform for SensorImagePixels<'_> {
    fn output_point(&self, pixel: f64, line: f64) -> Result<Option<(f64, f64)>> {
        let Some((longitude, latitude)) =
            self.model.longitude_latitude(pixel, line, self.heights)?
        else {
            return Ok(None);
        };
        Ok(converted(
            self.wgs84_to_output,
            Coord3d::new(longitude, latitude, 0.0),
        ))
    }

    fn image_pixel(&self, x: f64, y: f64) -> Result<Option<(f64, f64)>> {
        let Some((longitude, latitude)) = converted(self.output_to_wgs84, Coord3d::new(x, y, 0.0))
        else {
            return Ok(None);
        };
        self.model.pixel_line(longitude, latitude, self.heights)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SceneProduct {
    GeoTiff(PathBuf),
    Dimap(PathBuf),
    Til(PathBuf),
    Sentinel1(Sentinel1Scene),
}

impl fmt::Display for SceneProduct {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SceneProduct::GeoTiff(path) | SceneProduct::Dimap(path) | SceneProduct::Til(path) => {
                write!(formatter, "{}", path.display())
            }
            SceneProduct::Sentinel1(scene) => write!(formatter, "{}", scene.location),
        }
    }
}

pub struct SensorSceneOptions {
    pub product: SceneProduct,
    pub value_kinds: BandKinds,
    pub nodata: Option<f64>,
    pub continuous_kernel: Kernel,
    pub toa_reflectance: bool,
    pub crs: Crs,
    pub grid: SceneGrid,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SceneGrid {
    // the grid of gdalwarp without -tr
    Suggested,
    Resolution(f64),
    // a suggested grid starts from the edges of the scene, and the terrain can end inside it
    Within { extent: Bbox, resolution: f64 },
}

struct SensorScene {
    location: String,
    image: SceneImage,
    nodata: Option<f64>,
    bands_share_nodata: bool,
    continuous_kernel: Kernel,
    radiometry: Option<Box<dyn Radiometry>>,
    dtype: Dtype,
    bands: u16,
    value_kinds: BandKinds,
    crs: Crs,
    geometry: Box<dyn SensorGeometry>,
    level_models: Vec<Box<dyn SensorModel>>,
    output_to_wgs84: projicio_core::Transform,
    grid: GridSpec,
    extent: Bbox,
}

struct WholeSceneWarp {
    overview_level: usize,
    kernel_scale: (f64, f64),
}

pub(crate) struct OpenedScene {
    pub(crate) image: SceneImage,
    pub(crate) geometry: Box<dyn SensorGeometry>,
    pub(crate) radiometry: Option<Box<dyn Radiometry>>,
    pub(crate) center_height: Option<f64>,
    pub(crate) band_nodata: Option<f64>,
    pub(crate) dem_near_output_resolution: bool,
}

pub(crate) fn open_scene(product: &SceneProduct, toa_reflectance: bool) -> Result<OpenedScene> {
    match product {
        SceneProduct::GeoTiff(path) => {
            let (reader, _) = open_local_tiff(path)?;
            let coefficients = rpc_coefficients(path, &reader)?.ok_or_else(|| {
                in_file(
                    path,
                    "has no RPC numbers: no .RPB, no _rpc.txt and no RPCCoefficientTag".to_string(),
                )
            })?;
            Ok(OpenedScene {
                radiometry: match toa_reflectance {
                    true => Some(Box::new(digital_globe_reflectance_scales(
                        path,
                        reader.levels()[0].samples,
                    )?)),
                    false => None,
                },
                image: SceneImage::single(ImageFile::of_local_tiff(path, reader))?,
                geometry: Box::new(coefficients),
                center_height: None,
                band_nodata: None,
                dem_near_output_resolution: false,
            })
        }
        SceneProduct::Dimap(path) => dimap_scene(path, toa_reflectance),
        SceneProduct::Til(path) => til_scene(path, toa_reflectance),
        SceneProduct::Sentinel1(scene) => sentinel1_scene(scene),
    }
}

fn pixel_bounds(pixels: &[Option<(f64, f64)>]) -> Bbox {
    let mut covered = Bbox::new(
        f64::INFINITY,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NEG_INFINITY,
    );
    for &(pixel, line) in pixels.iter().flatten() {
        covered = covered.union(&Bbox::new(pixel, line, pixel, line));
    }
    covered
}

fn with_partial_nodata_as_values(bands: &[TypedBand], nodata: f64) -> Result<Vec<TypedBand>> {
    let mut rasters: Vec<Raster> = bands
        .iter()
        .map(|band| Ok(band.to_raster()?.into_owned()))
        .collect::<Result<_>>()?;
    for index in 0..rasters[0].data().len() {
        // gdalwarp -srcnodata leaves out a pixel only where every band is nodata
        if rasters.iter().all(|raster| raster.data()[index].is_nan()) {
            continue;
        }
        for raster in &mut rasters {
            let value = &mut raster.data_mut()[index];
            if value.is_nan() {
                *value = nodata;
            }
        }
    }
    Ok(rasters.into_iter().map(TypedBand::F64).collect())
}

fn narrowed_with_partial_nodata(
    bands: Vec<TypedBand>,
    dtype: Dtype,
    nodata: f64,
) -> Result<Vec<TypedBand>> {
    let mut rasters: Vec<Raster> = bands
        .into_iter()
        .map(|band| Ok(band.to_raster()?.into_owned()))
        .collect::<Result<_>>()?;
    let range = dtype
        .format()
        .integer_range()
        .expect("only integer bands have a nodata value");
    let (lowest, highest) = (*range.start() as f64, *range.end() as f64);
    let rounds_to_nodata = |value: f64| (value + 0.5).floor().clamp(lowest, highest) == nodata;
    for index in 0..rasters[0].data().len() {
        // gdal's GWKAvoidNoDataMultiBand moves values off the nodata only where every band rounds to it
        if rasters
            .iter()
            .all(|raster| rounds_to_nodata(raster.data()[index]))
        {
            continue;
        }
        for raster in &mut rasters {
            let value = &mut raster.data_mut()[index];
            if rounds_to_nodata(*value) {
                *value = f64::NAN;
            }
        }
    }
    rasters
        .iter()
        .map(|raster| narrowed_raster(dtype, raster))
        .collect()
}

fn target_aligned(extent: &Bbox, resolution: f64) -> Bbox {
    // gdalwarp -tr with -tap puts pixel edges at multiples of the resolution
    let below = |coordinate: f64| (coordinate / resolution).floor() * resolution;
    let above = |coordinate: f64| (coordinate / resolution).ceil() * resolution;
    Bbox::new(
        below(extent.min_x),
        below(extent.min_y),
        above(extent.max_x),
        above(extent.max_y),
    )
}

impl SensorScene {
    fn new(
        options: SensorSceneOptions,
        opened: OpenedScene,
        heights: &SensorHeights,
    ) -> Result<SensorScene> {
        let OpenedScene {
            image,
            geometry,
            radiometry,
            band_nodata,
            ..
        } = opened;
        let location = options.product.to_string();
        let nodata = band_nodata.or(options.nodata);
        let bands = image.bands();
        if !options.value_kinds.fits(usize::from(bands)) {
            return Err(Error::Source(format!(
                "{:?} does not fit the {bands} bands of {location}",
                options.value_kinds
            )));
        }
        if (0..usize::from(bands)).any(|band| options.value_kinds.band(band) == ValueKind::Peak) {
            return Err(Error::Source(format!(
                "{location}: is resampled by a kernel or by nearest pixel, and a peak band takes neither"
            )));
        }
        let dtype = image.dtype(nodata)?;
        if image.masked() && !dtype.marks_absent_cells() {
            return Err(Error::Source(format!(
                "{location}: has a mask and no nodata value, and an rpc layer reads no mask"
            )));
        }
        let dtype = match &radiometry {
            Some(_) => Dtype::F32,
            None => dtype,
        };
        let base = image.levels()[0];
        let level_models = image
            .levels()
            .iter()
            .map(|level| geometry.level_model(LevelRatio::between(level, &base), heights))
            .collect::<Result<Vec<_>>>()?;
        let transform = |from: &Crs, to: &Crs| {
            projicio_core::Transform::new(&from.transform_input(), &to.transform_input())
                .map_err(|e| Error::Projection(e.to_string()))
        };
        let wgs84_to_output = transform(&Crs::wgs84(), &options.crs)?;
        let output_to_wgs84 = transform(&options.crs, &Crs::wgs84())?;
        let image_pixels = SensorImagePixels {
            model: level_models[0].as_ref(),
            heights,
            wgs84_to_output: &wgs84_to_output,
            output_to_wgs84: &output_to_wgs84,
        };
        let suggested =
            || suggested_warp_output(&image_pixels, base.width as f64, base.height as f64);
        let aligned = |extent: Bbox, resolution: f64| {
            let extent = target_aligned(&extent, resolution);
            ((0.0, 0.0), resolution, extent)
        };
        let (origin, base_resolution, extent) = match options.grid {
            SceneGrid::Within { extent, resolution } => aligned(extent, resolution),
            SceneGrid::Resolution(resolution) => aligned(suggested()?.extent, resolution),
            SceneGrid::Suggested => {
                let suggested = suggested()?;
                (
                    (suggested.extent.min_x, suggested.extent.max_y),
                    suggested.resolution,
                    suggested.extent,
                )
            }
        };
        let grid = GridSpec {
            origin_x: origin.0,
            origin_y: origin.1,
            base_resolution,
            chunk_px: 256,
            chunk_px_halving_levels: 0,
        };
        Ok(SensorScene {
            location,
            image,
            nodata,
            bands_share_nodata: band_nodata.is_none(),
            continuous_kernel: options.continuous_kernel,
            radiometry,
            dtype,
            bands,
            value_kinds: options.value_kinds,
            crs: options.crs,
            geometry,
            level_models,
            output_to_wgs84,
            grid,
            extent,
        })
    }

    fn whole_scene_warps(&self, heights: &SensorHeights) -> Result<Vec<WholeSceneWarp>> {
        (MIN_LEVEL..=MAX_LEVEL)
            .map(|level| self.whole_scene_warp(level, heights))
            .collect()
    }

    fn whole_scene_warp(&self, level: i8, heights: &SensorHeights) -> Result<WholeSceneWarp> {
        let resolution = self.grid.resolution_at(level);
        // extents a few ulps past a whole number of pixels end on it
        let pixels = |length: f64| (length / resolution * (1.0 - 1e-9)).ceil();
        let (columns, rows) = (pixels(self.extent.width()), pixels(self.extent.height()));
        let scene = WindowReq {
            bbox: Bbox::new(
                self.extent.min_x,
                self.extent.max_y - rows * resolution,
                self.extent.min_x + columns * resolution,
                self.extent.max_y,
            ),
            resolution,
            time: None,
        };
        let overview_level = self.overview_level(&scene, heights)?;
        let model = self.level_models[overview_level].as_ref();
        let failure = Mutex::new(None);
        let to_input_pixel = |column: f64, row: f64| {
            let x = scene.bbox.min_x + column * resolution;
            let y = scene.bbox.max_y - row * resolution;
            match self.image_pixel(model, x, y, heights) {
                Ok(pixel) => pixel,
                Err(error) => {
                    failure.lock().unwrap().get_or_insert(error);
                    None
                }
            }
        };
        let kernel_scale = kernel_scale(
            to_input_pixel,
            &ScaleWindow {
                first_column: 0.0,
                first_row: 0.0,
                columns: columns as usize,
                rows: rows as usize,
            },
        );
        if let Some(error) = failure.into_inner().unwrap() {
            return Err(error);
        }
        Ok(WholeSceneWarp {
            overview_level,
            kernel_scale,
        })
    }

    fn output_pattern(&self) -> CapsPattern {
        CapsPattern::Raster(RasterPattern {
            dtypes: SetField::one(BandDtypes::from(self.dtype)),
            bands: SetField::one(self.bands),
            crs: SetField::one(self.crs.clone()),
            resolution: ResRange::ANY,
            chunk_px: SetField::Any,
            value_kinds: SetField::one(self.value_kinds.clone()),
            masked: SetField::one(false),
        })
    }

    fn identity(&self) -> String {
        let tiles = self.image.tiles().iter();
        let tile_versions: Vec<&str> = tiles.map(|tile| tile.version()).collect();
        let proj_grids =
            proj_grid_versions(&Crs::wgs84().transform_input(), &self.crs.transform_input())
                .expect("open built a transform between the same crs");
        format!(
            "location={:?} tiles={tile_versions:?} proj_grids={proj_grids:?} geometry={} nodata={:?} continuous_kernel={:?} radiometry={:?} value_kinds={:?} crs={:?} grid={:?}",
            self.location,
            self.geometry.identity(),
            self.nodata,
            self.continuous_kernel,
            self.radiometry
                .as_ref()
                .map(|radiometry| radiometry.identity()),
            self.value_kinds,
            self.crs,
            self.grid
        )
    }

    fn dem_cells_per_unit(&self, dem: &Dem) -> Result<f64> {
        let step = self.grid.base_resolution;
        let x = (self.extent.min_x + self.extent.max_x) / 2.0;
        let y = (self.extent.min_y + self.extent.max_y) / 2.0;
        let dem_point = |x: f64, y: f64| {
            let (longitude, latitude) = self.longitude_latitude(x, y)?;
            dem.dem_point(longitude, latitude)
        };
        let (Some(center), Some(east), Some(north)) = (
            dem_point(x, y),
            dem_point(x + step, y),
            dem_point(x, y + step),
        ) else {
            return Err(Error::Projection(format!(
                "the middle of the scene, {x}, {y}, does not reach the DEM CRS"
            )));
        };
        let length = |to: (f64, f64)| (to.0 - center.0).hypot(to.1 - center.1);
        Ok(length(east).min(length(north)) / (step * dem.grid.geotransform[1]))
    }

    fn longitude_latitude(&self, x: f64, y: f64) -> Option<(f64, f64)> {
        converted(&self.output_to_wgs84, Coord3d::new(x, y, 0.0))
    }

    fn row_image_pixels(
        &self,
        model: &dyn SensorModel,
        points: &[(f64, f64)],
        heights: &SensorHeights,
    ) -> Result<Vec<Option<(f64, f64)>>> {
        let longitude_latitudes: Option<Vec<(f64, f64)>> = points
            .iter()
            .map(|&(x, y)| self.longitude_latitude(x, y))
            .collect();
        // gdal's warper hands the transformer a row of pixel centres at once, which takes the whole-line DEM path
        if let Some(longitude_latitudes) = longitude_latitudes {
            return model.pixel_lines(&longitude_latitudes, heights);
        }
        points
            .iter()
            .map(|&(x, y)| self.image_pixel(model, x, y, heights))
            .collect()
    }

    fn image_pixel(
        &self,
        model: &dyn SensorModel,
        x: f64,
        y: f64,
        heights: &SensorHeights,
    ) -> Result<Option<(f64, f64)>> {
        match self.longitude_latitude(x, y) {
            Some((longitude, latitude)) => model.pixel_line(longitude, latitude, heights),
            None => Ok(None),
        }
    }

    fn overview_level(&self, out: &WindowReq, heights: &SensorHeights) -> Result<usize> {
        let columns = (out.bbox.width() / out.resolution).round() as usize;
        let rows = (out.bbox.height() / out.resolution).round() as usize;
        // gdalwarp -ovr AUTO with -te and -tr maps a 10 by 10 lattice of output pixel corners to the full scene
        const LATTICE_POINTS: usize = 10;
        let along =
            |size: usize, index: usize| size as f64 * index as f64 / (LATTICE_POINTS - 1) as f64;
        let lattice: Vec<(f64, f64)> = (0..LATTICE_POINTS)
            .flat_map(|column| {
                (0..LATTICE_POINTS).map(move |row| {
                    (
                        out.bbox.min_x + along(columns, column) * out.resolution,
                        out.bbox.max_y - along(rows, row) * out.resolution,
                    )
                })
            })
            .collect();
        let pixels = self.row_image_pixels(self.level_models[0].as_ref(), &lattice, heights)?;
        let covered = pixel_bounds(&pixels);
        let ratio = |low: f64, high: f64, size: usize| match high > low {
            true => (high - low) / size as f64,
            false => 0.0,
        };
        let column_ratio = ratio(covered.min_x, covered.max_x, columns);
        let row_ratio = ratio(covered.min_y, covered.max_y, rows);
        let target_ratio = column_ratio.min(row_ratio);
        // gdal's GDALBandGetBestOverviewLevel allows overviews up to a tenth coarser than the target
        const RATIO_TOLERANCE: f64 = 0.1;
        if target_ratio < 1.0 + RATIO_TOLERANCE {
            return Ok(0);
        }
        let levels = self.image.levels();
        let base = &levels[0];
        let (mut best_level, mut best_ratio) = (0, 1.0);
        for (index, level) in levels.iter().enumerate().skip(1) {
            let level_ratio = (base.width as f64 / level.width as f64)
                .min(base.height as f64 / level.height as f64);
            if level_ratio >= target_ratio + RATIO_TOLERANCE || level_ratio <= best_ratio {
                continue;
            }
            best_level = index;
            best_ratio = level_ratio;
            if (target_ratio - level_ratio).abs() < RATIO_TOLERANCE {
                break;
            }
        }
        Ok(best_level)
    }

    fn orthorectified(
        &self,
        out: &WindowReq,
        whole_scene_warps: &[WholeSceneWarp],
        heights: &SensorHeights,
    ) -> Result<RasterChunk> {
        let output_level = self.grid.snap_level_below_base(out.resolution);
        let warp = &whole_scene_warps[(output_level - MIN_LEVEL) as usize];
        let model = self.level_models[warp.overview_level].as_ref();
        let resolution = out.resolution;
        let columns = (out.bbox.width() / resolution).round() as usize;
        let rows = (out.bbox.height() / resolution).round() as usize;
        let mut centres = Vec::with_capacity(columns * rows);
        for row in 0..rows {
            let y = out.bbox.max_y - (row as f64 + 0.5) * resolution;
            let points: Vec<(f64, f64)> = (0..columns)
                .map(|column| (out.bbox.min_x + (column as f64 + 0.5) * resolution, y))
                .collect();
            centres.extend(self.row_image_pixels(model, &points, heights)?);
        }
        let cells = OutputCells {
            centres,
            columns,
            rows,
        };
        Ok(RasterChunk {
            bands: RasterBands::new(self.resampled(&cells, warp, resolution)?)?,
            bbox: out.bbox,
            resolution,
            crs: self.crs.clone(),
        })
    }

    fn resampled(
        &self,
        cells: &OutputCells,
        warp: &WholeSceneWarp,
        resolution: f64,
    ) -> Result<Vec<TypedBand>> {
        // the 4 bytes of a sample and the 8 of its f64 come to 24 MiB for each window read at once
        const MOST_SAMPLES_READ_AT_ONCE: usize = 1 << 21;
        let scene_level = self.image.levels()[warp.overview_level];
        let (scale_x, scale_y) = warp.kernel_scale;
        let window = SceneWindow::covering(
            &cells.centres,
            self.continuous_kernel.reach(scale_x.min(scale_y)) + 1.0,
            (scene_level.width, scene_level.height),
        );
        let samples = window.columns * window.rows * usize::from(self.bands);
        if samples <= MOST_SAMPLES_READ_AT_ONCE || cells.columns.max(cells.rows) == 1 {
            return self.resampled_from(&window, cells, warp, resolution);
        }
        // a scene without overviews has 32 pixels along the side of a cell of the coarsest overview
        let parts = cells
            .halves()
            .into_iter()
            .map(|(part, offset)| Ok((self.resampled(&part, warp, resolution)?, offset)))
            .collect::<Result<Vec<_>>>()?;
        (0..usize::from(self.bands))
            .map(|band| {
                let placed: Vec<(&TypedBand, PixelOffset)> = parts
                    .iter()
                    .map(|(bands, offset)| (&bands[band], *offset))
                    .collect();
                mosaicked(&placed, cells.columns, cells.rows, resolution)
            })
            .collect()
    }

    fn resampled_from(
        &self,
        window: &SceneWindow,
        cells: &OutputCells,
        warp: &WholeSceneWarp,
        resolution: f64,
    ) -> Result<Vec<TypedBand>> {
        let level = warp.overview_level;
        let scene_level = self.image.levels()[level];
        let OutputCells {
            centres,
            columns,
            rows,
        } = cells;
        let scene_bands = self.image.read_window(
            level,
            (window.first_column, window.first_row),
            (window.columns, window.rows),
            self.nodata,
        )?;
        let shared_nodata = self
            .image
            .dtype(self.nodata)?
            .declared_nodata()
            .and_then(Nodata::f64)
            .filter(|_| self.bands_share_nodata && scene_bands.len() > 1);
        let scene_bands = match shared_nodata {
            Some(nodata) => with_partial_nodata_as_values(&scene_bands, nodata)?,
            None => scene_bands,
        };
        let scene_bands = match &self.radiometry {
            Some(radiometry) => radiometry.calibrated(
                &scene_bands,
                window,
                LevelRatio::between(&scene_level, &self.image.levels()[0]),
            )?,
            None => scene_bands,
        };
        // resampled_bands calls this at pixel centres only when it is given the kernel scale
        let to_input_pixel = |column: f64, row: f64| {
            centres[row as usize * *columns + column as usize].map(|(pixel, line)| {
                (
                    pixel - window.first_column as f64,
                    line - window.first_row as f64,
                )
            })
        };
        let bands: Vec<Vec<TypedBand>> = scene_bands
            .iter()
            .enumerate()
            .map(|(index, band)| {
                let resampling = match self.value_kinds.band(index) {
                    ValueKind::Categorical => Resampling::Nearest,
                    _ => Resampling::Kernel(self.continuous_kernel),
                };
                resampled_bands(
                    resampling,
                    std::slice::from_ref(band),
                    (*columns, *rows),
                    resolution,
                    || warp.kernel_scale,
                    to_input_pixel,
                )
            })
            .collect::<Result<_>>()?;
        let bands = bands.into_iter().flatten().collect();
        match shared_nodata {
            Some(nodata) if self.radiometry.is_none() => {
                narrowed_with_partial_nodata(bands, self.dtype, nodata)
            }
            _ => Ok(bands),
        }
    }
}

struct OutputCells {
    // the image pixel under the middle of each cell
    centres: Vec<Option<(f64, f64)>>,
    columns: usize,
    rows: usize,
}

impl OutputCells {
    fn halves(&self) -> [(OutputCells, PixelOffset); 2] {
        let is_wide = self.columns >= self.rows;
        let half = self.columns.max(self.rows) / 2;
        match is_wide {
            true => [
                self.part((0, 0), (half, self.rows)),
                self.part((half, 0), (self.columns - half, self.rows)),
            ],
            false => [
                self.part((0, 0), (self.columns, half)),
                self.part((0, half), (self.columns, self.rows - half)),
            ],
        }
    }

    fn part(
        &self,
        (first_column, first_row): (usize, usize),
        (columns, rows): (usize, usize),
    ) -> (OutputCells, PixelOffset) {
        let centres = self
            .centres
            .chunks_exact(self.columns)
            .skip(first_row)
            .take(rows)
            .flat_map(|row| &row[first_column..first_column + columns])
            .copied()
            .collect();
        let part = OutputCells {
            centres,
            columns,
            rows,
        };
        let offset = PixelOffset {
            col: first_column as isize,
            row: first_row as isize,
        };
        (part, offset)
    }
}

pub(crate) struct SceneWindow {
    pub(crate) first_column: usize,
    pub(crate) first_row: usize,
    pub(crate) columns: usize,
    pub(crate) rows: usize,
}

impl SceneWindow {
    fn covering(
        pixels: &[Option<(f64, f64)>],
        margin: f64,
        (width, height): (usize, usize),
    ) -> SceneWindow {
        let covered = pixel_bounds(pixels);
        let span = |low: f64, high: f64, limit: usize| {
            let first = (low - margin).floor().clamp(0.0, limit as f64) as usize;
            let end = (high + margin).ceil().clamp(0.0, limit as f64) as usize;
            match end > first {
                true => (first, end - first),
                false => (0, 1),
            }
        };
        let (first_column, columns) = span(covered.min_x, covered.max_x, width);
        let (first_row, rows) = span(covered.min_y, covered.max_y, height);
        SceneWindow {
            first_column,
            first_row,
            columns,
            rows,
        }
    }
}

pub struct SensorSource {
    scene: Arc<SensorScene>,
    whole_scene_warps: Arc<Vec<WholeSceneWarp>>,
    height: f64,
}

impl SensorSource {
    pub fn open(options: SensorSceneOptions, height: Option<f64>) -> Result<SensorSource> {
        let opened = open_scene(&options.product, options.toa_reflectance)?;
        // gdal's RPC transformer takes the product's HEIGHT_DEFAULT when given no height and no DEM, else 0
        let height = height.or(opened.center_height).unwrap_or(0.0);
        let heights = SensorHeights::Constant(height);
        let scene = SensorScene::new(options, opened, &heights)?;
        Ok(SensorSource {
            whole_scene_warps: Arc::new(scene.whole_scene_warps(&heights)?),
            scene: Arc::new(scene),
            height,
        })
    }

    pub fn height(&self) -> f64 {
        self.height
    }

    pub fn image(&self) -> &SceneImage {
        &self.scene.image
    }
}

impl Source for SensorSource {
    fn constraint(&self) -> Constraint {
        Constraint::Produces(CapsSet::one(self.scene.output_pattern()))
    }

    fn identity(&self) -> String {
        format!(
            "SensorSource {} height={:?}",
            self.scene.identity(),
            self.height
        )
    }

    fn grid(&self) -> GridSpec {
        self.scene.grid
    }

    fn extent(&self) -> Option<Bbox> {
        Some(self.scene.extent)
    }

    fn read<'a>(&'a self, req: &'a WindowReq) -> BoxFuture<'a, Result<Chunk>> {
        let (scene, warps) = (Arc::clone(&self.scene), Arc::clone(&self.whole_scene_warps));
        let (height, req) = (self.height, *req);
        Box::pin(async move {
            crate::engine::offload(move || {
                let heights = SensorHeights::Constant(height);
                scene
                    .orthorectified(&req, &warps, &heights)
                    .map(Chunk::Raster)
            })
            .await
        })
    }
}

struct CoarserDems {
    cells_per_unit: f64,
    // the levels finer than the output that are still read
    levels_below_output: f64,
    levels: Vec<Dem>,
}

impl CoarserDems {
    fn level_at(&self, resolution: f64) -> i8 {
        let level = (self.cells_per_unit * resolution).log2().floor() - self.levels_below_output;
        level.clamp(0.0, f64::from(MAX_LEVEL)) as i8
    }
}

pub struct SensorOrtho {
    scene: SensorScene,
    whole_scene_warps: Vec<WholeSceneWarp>,
    dem: Dem,
    coarser_dems: Option<CoarserDems>,
    dem_crs_name: String,
    dem_proj_grids: BTreeSet<String>,
}

// gdal's cubic DEM kernel reaches two cells past the cell under a point
const DEM_PLAN_MARGIN_CELLS: f64 = 3.0;

impl SensorOrtho {
    pub fn open(
        options: SensorSceneOptions,
        dem_source: &dyn Source,
        dem_crs: &iso19111::Crs,
        dem_options: DemOptions,
    ) -> Result<SensorOrtho> {
        let opened = open_scene(&options.product, options.toa_reflectance)?;
        let dem = Dem::new(
            DemGrid::of_source(dem_source)?,
            dem_crs,
            dem_options,
            opened.geometry.scene_point(),
        )?;
        let cells = SourceDemCells::new(dem_source)?;
        let heights = SensorHeights::Dem {
            dem: &dem,
            cells: &cells,
        };
        let dem_near_output_resolution = opened.dem_near_output_resolution;
        let (lowest, highest) = opened.geometry.lowest_and_highest_ground();
        let is_within = matches!(options.grid, SceneGrid::Within { .. });
        let scene = SensorScene::new(options, opened, &heights)?;
        let levels_below_output = match (dem_near_output_resolution, is_within) {
            (true, _) => Some(0.0),
            // gdal reads every cell, and a coarse overview over a laser scan has hundreds of millions of them under a chunk
            (false, true) => Some(1.0),
            (false, false) => None,
        };
        let coarser_dems = levels_below_output
            .map(|levels_below_output| {
                Ok::<_, Error>(CoarserDems {
                    cells_per_unit: scene.dem_cells_per_unit(&dem)?,
                    levels_below_output,
                    levels: (1..=MAX_LEVEL)
                        .map(|level| dem.at_level(&dem_source.grid(), level))
                        .collect(),
                })
            })
            .transpose()?;
        let whole_scene_warps = match (dem_near_output_resolution, is_within) {
            // the scales are means over the scene, and its DEM has tens of millions of cells under a sentinel-1 slice
            (true, _) => scene.whole_scene_warps(&SensorHeights::Constant(0.0))?,
            (false, true) => {
                let middle = SensorHeights::Constant((lowest + highest) / 2.0);
                scene.whole_scene_warps(&middle)?
            }
            (false, false) => scene.whole_scene_warps(&heights)?,
        };
        Ok(SensorOrtho {
            whole_scene_warps,
            dem,
            coarser_dems,
            scene,
            dem_crs_name: dem_crs.name().to_string(),
            dem_proj_grids: dem_proj_grids(dem_crs)?,
        })
    }
}

impl SensorOrtho {
    fn dem_at(&self, resolution: f64) -> &Dem {
        let Some(coarser) = &self.coarser_dems else {
            return &self.dem;
        };
        match coarser.level_at(resolution) {
            0 => &self.dem,
            level => &coarser.levels[level as usize - 1],
        }
    }
}

impl Transform for SensorOrtho {
    fn constraint(&self) -> Constraint {
        Constraint::Derived {
            input: CapsSet::any_raster(),
            passthrough: FieldMask {
                dtypes: false,
                bands: false,
                crs: false,
                resolution: false,
                chunk_px: true,
                value_kinds: false,
                masked: false,
            },
            output: self.scene.output_pattern(),
        }
    }

    fn identity(&self) -> String {
        let options = &self.dem.options;
        format!(
            "SensorOrtho {} dem_crs={:?} dem_proj_grids={:?} dem_interpolation={:?} dem_missing_value={:?} height={:?} height_scale={:?}",
            self.scene.identity(),
            self.dem_crs_name,
            self.dem_proj_grids,
            options.interpolation,
            options.missing_value,
            options.height,
            options.height_scale
        )
    }

    fn output_grid(
        &self,
        input: &GridSpec,
        _input_extent: Option<Bbox>,
    ) -> Result<(GridSpec, Option<Bbox>)> {
        let grid = GridSpec {
            chunk_px: input.chunk_px,
            ..self.scene.grid
        };
        Ok((grid, Some(self.scene.extent)))
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        let windows = self.plan_windows(out)?.into_iter();
        Ok(windows
            .reduce(|a, b| a.with_window(a.bbox.union(&b.bbox), a.resolution))
            .expect("plan_windows fails without a window"))
    }

    fn plan_windows(&self, out: &WindowReq) -> Result<Vec<WindowReq>> {
        let window = out.bbox;
        const EDGE_POINTS: usize = 21;
        let along = |index: usize, low: f64, high: f64| {
            low + (high - low) * index as f64 / (EDGE_POINTS - 1) as f64
        };
        let edge_points = (0..EDGE_POINTS).flat_map(|index| {
            let x = along(index, window.min_x, window.max_x);
            let y = along(index, window.min_y, window.max_y);
            [
                (x, window.min_y),
                (x, window.max_y),
                (window.min_x, y),
                (window.max_x, y),
            ]
        });
        let longitude_latitudes: Vec<(f64, f64)> = edge_points
            .filter_map(|(x, y)| self.scene.longitude_latitude(x, y))
            .collect();
        let dem = self.dem_at(out.resolution);
        let windows = dem.cell_windows(longitude_latitudes, DEM_PLAN_MARGIN_CELLS);
        if windows.is_empty() {
            return Err(Error::Projection(format!(
                "no point of the window {:?} reaches the DEM CRS",
                out.bbox
            )));
        }
        let resolution = dem.grid.geotransform[1];
        Ok(windows
            .into_iter()
            .map(|bbox| out.with_window(bbox, resolution))
            .collect())
    }

    fn spread(&self, _dirty: &Bbox, _resolution: f64) -> DirtyArea {
        DirtyArea::All
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        self.compute_windows(out, std::slice::from_ref(input))
    }

    fn compute_windows(&self, out: &WindowReq, inputs: &[Chunk]) -> Result<Chunk> {
        let dem = self.dem_at(out.resolution);
        let cells = inputs
            .iter()
            .map(|input| DemWindow::from_chunk(input.raster()?, &dem.grid))
            .collect::<Result<Vec<_>>>()?;
        let heights = SensorHeights::Dem { dem, cells: &cells };
        self.scene
            .orthorectified(out, &self.whole_scene_warps, &heights)
            .map(Chunk::Raster)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pixel_is_nodata_only_where_every_band_is() {
        let dtype = Dtype::U16 { nodata: Some(0) };
        let raster =
            |values: &[f64]| Raster::from_vec(values.len(), 1, values.to_vec(), 1.0, f64::NAN);
        let narrowed_samples = |bands: Vec<TypedBand>| -> Vec<Vec<u16>> {
            narrowed_with_partial_nodata(bands, dtype, 0.0)
                .unwrap()
                .iter()
                .map(|band| match band {
                    TypedBand::U16 { samples, .. } => samples.values().to_vec(),
                    other => panic!("{:?}", other.format()),
                })
                .collect()
        };

        let scene = [[f64::NAN, f64::NAN, 8.0], [f64::NAN, 40.0, 9.0]]
            .map(|values| narrowed_raster(dtype, &raster(&values).unwrap()).unwrap());
        let resampled = resampled_bands(
            Resampling::Kernel(Kernel::Bilinear),
            &with_partial_nodata_as_values(&scene, 0.0).unwrap(),
            (3, 1),
            1.0,
            || (1.0, 1.0),
            |column, row| Some((if column < 2.0 { column + 0.25 } else { column }, row)),
        );
        assert_eq!(
            narrowed_samples(resampled.unwrap()),
            [[0, 2, 8], [0, 32, 9]]
        );

        let one_cell = |value: f64| TypedBand::F64(raster(&[value]).unwrap());
        assert_eq!(
            narrowed_samples(vec![one_cell(0.2), one_cell(3.0)]),
            [[0], [3]]
        );
        assert_eq!(
            narrowed_samples(vec![one_cell(0.2), one_cell(0.3)]),
            [[1], [1]]
        );
        assert_eq!(
            narrowed_samples(vec![one_cell(-4.0), one_cell(3.0)]),
            [[0], [3]]
        );
        assert_eq!(
            narrowed_samples(vec![one_cell(-4.0), one_cell(0.3)]),
            [[1], [1]]
        );
    }
}
