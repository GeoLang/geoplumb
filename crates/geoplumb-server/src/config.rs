//! the layer file: one entry per served layer, either a source plus an
//! ordered op pipeline or several inputs joined by a fanin. every layer
//! ends reprojected to web mercator and encoded as png, or as vector tiles
//! where the chain ends in features, so the file says what varies and
//! nothing else

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use geoplumb::caps::{Dtype, ValueKind};
use geoplumb::elements::color_relief::{ColorFile, ColorSelection, ValueRange};
use geoplumb::elements::plant_water_use::WeatherBands;
use geoplumb::elements::sensor_ortho::SceneProduct;
use geoplumb::elements::sentinel1::{
    Backscatter, Polarisation, ProductLocation, Sentinel1Bands, Sentinel1Scene,
};
use geoplumb::elements::tasseled_cap::ReflectanceKind;
use geoplumb::elements::{
    Burn, ColorRelief, Composite, Connectedness, DepressionRouting, DistanceUnits, FlowPartition,
    FocalOp, GridAlgorithm, IdwGrid, ItemMask, OsmLayer, PointGrid, RaindropEnd,
    RuggednessAlgorithm, SasTokenService, SearchEllipse, Sentinel2Band, SlopeUnit,
    SmoothingStrength, SolarOutput, Spline, StacSearch, TravelCost,
};
use geoplumb::{Crs, TimeInterval, Transform};
use nubis_core::SplineSettings;
use projicio_core::registry::CrsCode;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use terrano_core::{BinaryOp, Crest, SampleFormat, UnaryOp};
use topoi_core::MultiPolygon;
use topoi_core::geojson::FeatureGeometry;

use crate::fire::{FireConditions, FireStart};
use crate::suitability::SuitabilityTables;

use crate::raster_op::{GroundwaterConfig, PollutionConfig};

/// the gray range png encoding stretches over when neither an op nor the
/// layer names one, hillshade's own range
const DEFAULT_GRAY: (f64, f64) = (0.0, 255.0);
/// slope is degrees from horizontal
const DEGREES_GRAY: (f64, f64) = (0.0, 90.0);
const PERCENT_GRAY: (f64, f64) = (0.0, 100.0);
/// aspect is compass degrees
const ASPECT_GRAY: (f64, f64) = (0.0, 360.0);
// viewshed cells are 0 where hidden and 1 where visible
const VIEWSHED_GRAY: (f64, f64) = (0.0, 1.0);
const SUITABILITY_GRAY: (f64, f64) = (0.0, 1.0);

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default, rename = "layer")]
    pub layers: Vec<LayerConfig>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LayerConfig {
    /// url path segment the tiles are served under
    pub name: String,
    /// the one source a linear layer reads, against `input` plus `fanin`
    /// for a layer joining several
    pub source: Option<SourceConfig>,
    #[serde(default, rename = "input")]
    pub inputs: Vec<InputConfig>,
    pub fanin: Option<FaninConfig>,
    /// the chain over the source, or the chain after the fanin where the
    /// layer has one
    #[serde(default, rename = "op")]
    pub ops: Vec<OpConfig>,
    /// the value range the png encoding stretches over, overriding the one
    /// the ops imply, `gray = { min = 0.0, max = 3.0 }`
    pub gray: Option<RangeConfig>,
    pub ramp: Option<PathBuf>,
    pub work_area: Option<WorkAreaConfig>,
}

// the grid every source of the layer is reprojected onto before any op, and the region an op computes as a whole, in units of `crs`
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkAreaConfig {
    pub crs: CrsConfig,
    pub region: [f64; 4],
    pub resolution: f64,
}

impl WorkAreaConfig {
    fn check(&self) -> Result<(), String> {
        let [min_x, min_y, max_x, max_y] = self.region;
        let has_area =
            self.region.iter().all(|edge| edge.is_finite()) && min_x < max_x && min_y < max_y;
        if !has_area {
            return Err(format!(
                "the work_area region {:?} is not min_x, min_y, max_x, max_y with each min below its max",
                self.region
            ));
        }
        if !(self.resolution.is_finite() && self.resolution > 0.0) {
            return Err(format!(
                "work_area needs a positive resolution, got {}",
                self.resolution
            ));
        }
        Ok(())
    }
}

/// one input of a fan-in layer: a source and the chain over it, the pair
/// a linear layer names at the top level
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InputConfig {
    pub source: SourceConfig,
    #[serde(default, rename = "op")]
    pub ops: Vec<OpConfig>,
}

/// what a layer reads: one source, or several inputs and the element
/// joining them
pub enum LayerShape<'a> {
    Single(&'a SourceConfig),
    Fanin(&'a FaninConfig, &'a [InputConfig]),
}

/// how a fan-in layer joins its inputs. `mosaic` takes the first input
/// with a value at a pixel, `combine` runs a per-cell binary op across
/// two or more from first to last, `pansharpen` sharpens a multispectral input with a
/// panchromatic one, `onnx` feeds them to a model's inputs in the model's order
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
pub enum FaninConfig {
    Mosaic,
    Combine { op: BinaryOpConfig },
    // otb's BundleToPerfectSensor with method rcs, the panchromatic input first
    Pansharpen,
    Onnx(Box<OnnxConfig>),
}

/// the per-cell operation a `combine` runs over its inputs, none of
/// them taking a constant
#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum BinaryOpConfig {
    Add,
    Subtract,
    Multiply,
    Divide,
    Min,
    Max,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RangeConfig {
    pub min: f64,
    pub max: f64,
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ColorSelectionConfig {
    #[default]
    Interpolate,
    Exact,
    Nearest,
}

impl From<ColorSelectionConfig> for ColorSelection {
    fn from(selection: ColorSelectionConfig) -> ColorSelection {
        match selection {
            ColorSelectionConfig::Interpolate => ColorSelection::Interpolate,
            ColorSelectionConfig::Exact => ColorSelection::Exact,
            ColorSelectionConfig::Nearest => ColorSelection::Nearest,
        }
    }
}

pub enum PngEncoding {
    Gray { min: f64, max: f64 },
    Ramp(ColorRelief),
    Rgba,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
pub enum SourceConfig {
    Stac {
        api: String,
        collection: String,
        assets: Vec<String>,
        /// anchor bbox, min lon, min lat, max lon, max lat. searched once
        /// at startup to fix the grid, crs and band count, pulls past it
        /// search lazily, so it wants to be a populated corner of the
        /// collection rather than the whole world
        bbox: [f64; 4],
        /// the interval every pull takes when it names none
        datetime: Option<String>,
        composite: Option<CompositeConfig>,
        #[serde(default)]
        value_kind: AssetValueKindsConfig,
        item_mask: Option<ItemMaskConfig>,
        poll_seconds: Option<u64>,
        sas_token: Option<SasTokenConfig>,
        #[serde(skip)]
        needs_one_sun_position: bool,
    },
    Cog {
        path: Option<PathBuf>,
        url: Option<String>,
        #[serde(default)]
        value_kind: ValueKindConfig,
        nodata: Option<f64>,
        poll_seconds: Option<u64>,
        rpc: Option<OrthoConfig>,
    },
    Dimap {
        path: PathBuf,
        #[serde(default)]
        value_kind: ValueKindConfig,
        nodata: Option<f64>,
        #[serde(default)]
        toa_reflectance: bool,
        rpc: OrthoConfig,
    },
    Til {
        path: PathBuf,
        #[serde(default)]
        value_kind: ValueKindConfig,
        nodata: Option<f64>,
        #[serde(default)]
        toa_reflectance: bool,
        rpc: OrthoConfig,
    },
    Sentinel1 {
        path: Option<PathBuf>,
        url: Option<String>,
        item: Option<String>,
        sas_token: Option<SasTokenConfig>,
        orbit: Option<PathBuf>,
        polarisations: Vec<Polarisation>,
        calibration: BackscatterConfig,
        #[serde(default = "removes_noise")]
        remove_noise: bool,
        #[serde(default)]
        value_kind: ValueKindConfig,
        ortho: OrthoConfig,
    },
    // bands of a sentinel-2 L1C or L2A .SAFE directory in the order named, as reflectance
    Sentinel2 {
        path: PathBuf,
        bands: Vec<Sentinel2Band>,
    },
    /// a feature collection read whole at startup, lon/lat per rfc 7946
    Geojson {
        path: PathBuf,
    },
    // table defaults to the first feature table, crs to the table's srs
    Gpkg {
        path: PathBuf,
        table: Option<String>,
        crs: Option<CrsConfig>,
    },
    // a geoparquet file read row group by row group, from a local `path` or a
    // `url` that answers range requests. crs defaults to the file's crs
    Geoparquet {
        path: Option<PathBuf>,
        url: Option<String>,
        crs: Option<CrsConfig>,
    },
    // a shapefile read whole at startup, `path` naming the .shp. crs defaults
    // to the crs the .prj beside it holds
    Shapefile {
        path: PathBuf,
        crs: Option<CrsConfig>,
    },
    // one layer of an esri file geodatabase read whole at startup, `path` naming the .gdb
    // directory. layer may be left out when the geodatabase holds one, crs defaults to the layer's
    Filegdb {
        path: PathBuf,
        layer: Option<String>,
        crs: Option<CrsConfig>,
    },
    // a flatgeobuf file read window by window through its spatial index, from a
    // local `path` or a `url` that answers range requests. crs defaults to the header's
    Flatgeobuf {
        path: Option<PathBuf>,
        url: Option<String>,
        crs: Option<CrsConfig>,
    },
    // an esri json feature set read whole at startup, from a local `path` or a query `url` paged
    // through as gdal pages it. crs defaults to the response's spatialReference
    Esrijson {
        path: Option<PathBuf>,
        url: Option<String>,
        crs: Option<CrsConfig>,
    },
    Kml {
        path: PathBuf,
        layer: Option<String>,
    },
    // one of the five layers gdal's OSM driver reads from an .osm.pbf, read whole at startup
    Osm {
        path: PathBuf,
        layer: OsmLayer,
    },
    // one of the five layers gdal's GPX driver reads from a gpx file: waypoints, routes, tracks, route_points or
    // track_points
    Gpx {
        path: PathBuf,
        layer: String,
    },
    // one feature type of a gml file, such as a saved WFS GetFeature response. layer may be left out when the file
    // holds one, crs defaults to the srsName gdal's GML driver takes for the layer
    Gml {
        path: PathBuf,
        layer: Option<String>,
        crs: Option<CrsConfig>,
    },
    // one table or view of a sqlite or spatialite database, read whole at startup as gdal's SQLite driver reads it.
    // layer may be left out when the database lists one, crs defaults to the srid of the layer's geometry column
    Sqlite {
        path: PathBuf,
        layer: Option<String>,
        crs: Option<CrsConfig>,
    },
    // a mapinfo .tab or .mif read whole at startup as gdal's MapInfo File driver reads it, crs defaults to its CoordSys
    Mapinfo {
        path: PathBuf,
        crs: Option<CrsConfig>,
    },
    // an autocad .dxf, ascii or binary, read whole at startup as gdal's DXF driver reads it. dxf carries no crs
    Dxf {
        path: PathBuf,
        crs: CrsConfig,
    },
    // a csv of points read whole at startup, `x` and `y` naming the
    // coordinate columns. csv carries no crs, so the layer file names it
    Csv {
        path: PathBuf,
        x: String,
        y: String,
        crs: CrsConfig,
    },
    /// a las point cloud read whole at startup. points are not pixels, so
    /// the chain over it needs an `idw` or a `grid`
    Las {
        path: PathBuf,
        /// the crs the file's coordinates are in, which las itself does
        /// not carry in a form the reader trusts
        crs: CrsConfig,
    },
    // a cloud-optimized point cloud read node by node, from a local `path` or
    // a `url` that answers range requests. like `las` the chain needs an `idw` or a `grid`.
    // crs defaults to the file's wkt crs record
    Copc {
        path: Option<PathBuf>,
        url: Option<String>,
        crs: Option<CrsConfig>,
    },
    // one variable of a netcdf classic, 64-bit offset or netcdf-4 file or an
    // hdf5 file, from a local `path` or a `url`, its last two dimensions y and x
    Netcdf {
        path: Option<PathBuf>,
        url: Option<String>,
        variable: String,
        crs: Option<CrsConfig>,
        datetime: Option<String>,
        #[serde(default)]
        select: BTreeMap<String, usize>,
        #[serde(default)]
        value_kind: ValueKindConfig,
    },
    // one array of a zarr v2 or v3 store, from a local `path` or a `url`, its
    // last two dimensions y and x
    Zarr {
        path: Option<PathBuf>,
        url: Option<String>,
        array: String,
        x_coordinate: Option<String>,
        y_coordinate: Option<String>,
        crs: Option<CrsConfig>,
        datetime: Option<String>,
        #[serde(default)]
        select: BTreeMap<String, usize>,
        #[serde(default)]
        value_kind: ValueKindConfig,
    },
    // a gdal vrt of geotiffs, read window by window
    Vrt {
        path: PathBuf,
        #[serde(default)]
        value_kind: ValueKindConfig,
    },
    // a JPEG 2000 file, .jp2 or .j2k, read window by window
    Jp2 {
        path: PathBuf,
        #[serde(default)]
        value_kind: ValueKindConfig,
    },
    // web mercator tiles from a url with {z}, {x} and {y}, or {-y} for rows counted from the
    // south. bands defaults to 3, as in gdal's WMS driver
    #[serde(rename = "xyz_tiles")]
    XyzTiles {
        url: String,
        max_zoom: u8,
        bands: Option<u16>,
    },
    // one layer of a wmts service, from its GetCapabilities url. tile_matrix_set defaults to the
    // layer's first, style to its default and bands to 4, as in gdal's WMTS driver
    Wmts {
        url: String,
        layer: String,
        tile_matrix_set: Option<String>,
        style: Option<String>,
        bands: Option<u16>,
    },
    // image tiles in an .mbtiles file, transparent where a tile is missing
    #[serde(rename = "mbtiles_raster")]
    MbtilesRaster {
        path: PathBuf,
        bands: Option<u16>,
    },
    // GetMap requests from the url gdal's WMS: connection string takes
    Wms {
        url: String,
    },
    // one coverage of a wcs 2.0.1 service, a GetCoverage per window. nodata defaults to the one
    // of the server's GeoTIFFs, else of its DescribeCoverage
    Wcs {
        url: String,
        coverage: String,
        nodata: Option<f64>,
        #[serde(default)]
        value_kind: ValueKindConfig,
    },
    // a postgis `table` or `sql` query with a geometry column, read chunk by chunk with `&&`
    // queries the spatial index can answer. crs defaults to the crs of the geometries' srid
    Postgis {
        connection: String,
        table: Option<String>,
        sql: Option<String>,
        geometry_column: Option<String>,
        crs: Option<CrsConfig>,
    },
    // the in-db tiles of a postgis raster column read as one raster, as gdal's PostGISRaster
    // driver reads a table with mode=2
    #[serde(rename = "postgis_raster")]
    PostgisRaster {
        connection: String,
        table: String,
        column: Option<String>,
        #[serde(default)]
        value_kind: ValueKindConfig,
    },
    // one field of a grib2 file, 1-based
    Grib {
        path: PathBuf,
        message: usize,
        #[serde(default)]
        value_kind: ValueKindConfig,
    },
    Aaigrid(RasterFileConfig),
    Xyz(RasterFileConfig),
    Envi(RasterFileConfig),
    Hfa(RasterFileConfig),
    Srtmhgt(RasterFileConfig),
    Ehdr(RasterFileConfig),
    // vector tiles at the zoom level gdal reads: `path` names a zoom level directory of an mvt
    // tileset, or an .mbtiles or .pmtiles file, read at its maximum zoom. layer may be left out
    // when the tileset holds one
    Mvt(VectorTileConfig),
    Mbtiles(VectorTileConfig),
    Pmtiles(VectorTileConfig),
}

// gdal's MBTiles driver gives 4 bands whatever the tiles hold
pub(crate) const MBTILES_RASTER_BANDS: u16 = 4;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VectorTileConfig {
    pub path: PathBuf,
    pub layer: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RasterFileConfig {
    pub path: PathBuf,
    pub crs: Option<CrsConfig>,
    #[serde(default)]
    pub value_kind: ValueKindConfig,
}

fn removes_noise() -> bool {
    true
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BackscatterConfig {
    Sigma0,
    Beta0,
    Gamma0,
}

impl From<BackscatterConfig> for Backscatter {
    fn from(backscatter: BackscatterConfig) -> Backscatter {
        match backscatter {
            BackscatterConfig::Sigma0 => Backscatter::Sigma0,
            BackscatterConfig::Beta0 => Backscatter::Beta0,
            BackscatterConfig::Gamma0 => Backscatter::Gamma0,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OrthoConfig {
    pub crs: Option<String>,
    pub dem: Option<String>,
    pub dem_crs: Option<String>,
    pub dem_interpolation: Option<DemInterpolationConfig>,
    pub dem_missing_value: Option<f64>,
    pub height: Option<f64>,
    pub height_scale: Option<f64>,
    pub resampling: Option<OrthoResamplingConfig>,
    pub resolution: Option<f64>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OrthoResamplingConfig {
    Bilinear,
    Cubic,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DemInterpolationConfig {
    Near,
    Bilinear,
    Cubic,
}

impl OrthoConfig {
    fn check(&self, table: &str, value_kind: ValueKindConfig) -> Result<(), String> {
        if self.resampling.is_some() && matches!(value_kind, ValueKindConfig::Categorical) {
            return Err(format!(
                "{table} sets resampling, and categorical bands are resampled by nearest pixel"
            ));
        }
        if self
            .resolution
            .is_some_and(|resolution| !(resolution.is_finite() && resolution > 0.0))
        {
            return Err(format!("{table} has a resolution that is no pixel size"));
        }
        let dem_keys = [
            ("dem_crs", self.dem_crs.is_some()),
            ("dem_interpolation", self.dem_interpolation.is_some()),
            ("dem_missing_value", self.dem_missing_value.is_some()),
            ("height_scale", self.height_scale.is_some()),
        ];
        match (&self.dem, &self.dem_crs) {
            (Some(_), None) => Err(format!(
                "{table} names a dem and no dem_crs, and dem_crs says which heights the DEM holds, \
                 such as EPSG:4326+3855 above EGM2008 or EPSG:4979 above the ellipsoid"
            )),
            (None, _) => match dem_keys.iter().find(|(_, set)| *set) {
                Some((key, _)) => Err(format!("{table} sets {key}, which applies only with a dem")),
                None => Ok(()),
            },
            (Some(_), Some(_)) => Ok(()),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ValueKindConfig {
    #[default]
    Continuous,
    Categorical,
    Peak,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum AssetValueKindsConfig {
    // `value_kind = "categorical"`
    EveryAsset(ValueKindConfig),
    // `value_kind = { scl = "categorical" }`, an asset left out is continuous
    PerAsset(BTreeMap<String, ValueKindConfig>),
}

impl Default for AssetValueKindsConfig {
    fn default() -> Self {
        AssetValueKindsConfig::EveryAsset(ValueKindConfig::Continuous)
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ItemMaskConfig {
    pub asset: String,
    pub valid_values: Vec<f64>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SasTokenConfig {
    url: String,
    storage_host: String,
}

impl From<SasTokenConfig> for SasTokenService {
    fn from(config: SasTokenConfig) -> SasTokenService {
        SasTokenService {
            url: config.url,
            storage_host: config.storage_host,
        }
    }
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CompositeConfig {
    Latest,
    Mean,
    Median,
    Min,
    Max,
    /// takes the percent, e.g. `composite = { percentile = 90.0 }`
    Percentile(f64),
    StdDev,
    Count,
    GapFill {
        longest_gap_days: u32,
        #[serde(default = "default_days_band")]
        days_band: bool,
    },
}

fn default_days_band() -> bool {
    true
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderConfig {
    Cpu,
    Cuda,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ModelOutputConfig {
    Classes,
    Values,
    Boxes,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BoxOutputsConfig {
    pub boxes: String,
    pub scores: String,
    pub labels: String,
    pub masks: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OnnxConfig {
    pub model: PathBuf,
    pub provider: ProviderConfig,
    pub output: ModelOutputConfig,
    pub model_output: Option<String>,
    pub box_outputs: Option<BoxOutputsConfig>,
    pub threshold: Option<f32>,
    pub mean: Vec<f32>,
    #[serde(rename = "std")]
    pub standard_deviation: Vec<f32>,
    pub halo: u32,
    pub overlap: u32,
    pub resolution: f64,
}

impl OnnxConfig {
    fn gray_range(&self) -> Option<(f64, f64)> {
        (self.output == ModelOutputConfig::Boxes).then_some(DEFAULT_GRAY)
    }
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(tag = "filter", rename_all = "lowercase", deny_unknown_fields)]
pub enum DespeckleConfig {
    Lee { radius: u32, looks: f64 },
    Kuan { radius: u32, looks: f64 },
    Frost { radius: u32, deramp: f64 },
    GammaMap { radius: u32, looks: f64 },
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(tag = "algorithm", rename_all = "lowercase", deny_unknown_fields)]
pub enum GridConfig {
    Invdist {
        power: Option<f64>,
        radius_pixels: Option<f64>,
        minimum_points: Option<usize>,
    },
    Invdistnn {
        #[serde(default = "gdal_grid_power")]
        power: f64,
        #[serde(default)]
        smoothing_pixels: f64,
        radius_pixels: f64,
        #[serde(default = "gdal_grid_maximum_points")]
        maximum_points: usize,
        #[serde(default)]
        minimum_points: usize,
    },
    Nearest {
        x_radius_pixels: f64,
        y_radius_pixels: f64,
        #[serde(default)]
        angle_degrees: f64,
    },
    Average {
        x_radius_pixels: f64,
        y_radius_pixels: f64,
        #[serde(default)]
        angle_degrees: f64,
        #[serde(default)]
        minimum_points: usize,
    },
    Linear {
        radius_pixels: f64,
        #[serde(default = "default_triangulation_margin_pixels")]
        triangulation_margin_pixels: f64,
    },
}

fn gdal_grid_power() -> f64 {
    2.0
}

fn gdal_grid_maximum_points() -> usize {
    12
}

fn default_triangulation_margin_pixels() -> f64 {
    16.0
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ThresholdTraining {
    pub crs: CrsConfig,
    pub region: [f64; 4],
    pub resolution: f64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum OpConfig {
    Onnx(OnnxConfig),
    // a random forest trained at load on the pixels under the labels
    Classifier {
        labels: Box<SourceConfig>,
        property: String,
        crs: CrsConfig,
        resolution: f64,
        #[serde(default = "default_max_samples_per_class")]
        max_samples_per_class: usize,
        #[serde(default = "default_trees")]
        trees: u16,
        #[serde(default)]
        seed: u64,
    },
    // otb's DimensionalityReduction with method pca
    #[serde(rename = "pca")]
    PrincipalComponents {
        crs: CrsConfig,
        region: [f64; 4],
        resolution: f64,
        components: usize,
    },
    // otb's KMeansClassification
    #[serde(rename = "kmeans")]
    KMeans {
        crs: CrsConfig,
        region: [f64; 4],
        resolution: f64,
        clusters: usize,
        #[serde(default = "default_max_samples")]
        max_samples: usize,
        #[serde(default)]
        seed: u64,
    },
    // Otsu's threshold on a normalized difference of green and infrared, 1 on water and 0 on land
    WaterMap(ThresholdTraining),
    // Otsu's threshold on any band, 1 from it on and 0 below
    AutomaticThreshold(ThresholdTraining),
    // i.tasscap, over blue, green, red, near infrared and both shortwave infrared bands
    TasseledCap {
        reflectance: ReflectanceKind,
    },
    // reference evapotranspiration of FAO 56, by penman and monteith or by hargreaves
    PlantWaterUse {
        date: String,
        weather: WeatherBands,
    },
    // i.topo.corr with method c-factor, the sun's angles in degrees, `dem` and `classes` other layers of the file
    TopographicCorrection {
        dem: String,
        classes: Option<String>,
        sun_zenith: Option<f64>,
        sun_azimuth: Option<f64>,
        crs: CrsConfig,
        region: [f64; 4],
        resolution: f64,
    },
    Hillshade {
        azimuth: f64,
        altitude: f64,
    },
    Bandmath {
        expr: String,
        /// the value range the gray encoding stretches over
        min: f64,
        max: f64,
    },
    /// one date for each band, separated by commas
    Trend {
        dates: String,
    },
    Slope {
        #[serde(default)]
        unit: SlopeUnit,
    },
    Aspect,
    #[serde(rename = "tri")]
    Ruggedness {
        #[serde(default)]
        algorithm: RuggednessAlgorithm,
    },
    #[serde(rename = "tpi")]
    TopographicPosition,
    Roughness,
    Focal {
        op: FocalOpConfig,
        /// the window is the square of side `2 * radius + 1` cells
        radius: u32,
    },
    // the window is `2 * radius + 1` cells a side
    ForestFragmentation {
        forest_classes: Vec<f64>,
        radius: u32,
    },
    Despeckle(DespeckleConfig),
    // r.slope.aspect pcurvature and tcurvature, and r.param.scale profc with a distance
    ProfileCurvature {
        #[serde(default)]
        distance_metres: Option<f64>,
    },
    TangentialCurvature {
        #[serde(default)]
        distance_metres: Option<f64>,
    },
    // the mrvbf of gallant and dowling 2003
    ValleyFlatness,
    // r.geomorphon -m with its search and flat
    Geomorphon {
        search_metres: f64,
        flatness_degrees: f64,
    },
    // whitebox's FeaturePreservingSmoothing
    SmoothTerrain {
        #[serde(default)]
        strength: SmoothingStrength,
        #[serde(default = "default_largest_height_change")]
        largest_change_metres: f64,
    },
    // the six slope positions of weiss 2001 from the deviation in one window
    SlopePosition {
        distance_metres: f64,
        #[serde(default = "default_slope_position_flatness")]
        flatness_degrees: f64,
    },
    // two bands, the deviation from the mean height farthest from 0 and the distance it was found at
    LargestDeviation {
        smallest_distance_metres: f64,
        largest_distance_metres: f64,
    },
    // the percent of the window that is lower
    HeightPercentile {
        distance_metres: f64,
    },
    // otb's MeanShiftSmoothing, `radius` in pixels and `range` in the units of the bands
    MeanShift {
        radius: u32,
        range: f64,
    },
    // otb's HaralickTextureExtraction with its simple set of features, `offset` in columns and rows
    Texture {
        min: f64,
        max: f64,
        bins: u16,
        radius: u32,
        offset: [i32; 2],
    },
    Mask {
        /// index of the band the quality codes are read from
        band: usize,
        /// the codes a pixel is kept for, matched exactly
        valid_values: Vec<f64>,
    },
    Reclassify {
        classes: Vec<ClassRange>,
    },
    Unary {
        op: UnaryOpConfig,
    },
    Rasterize {
        burn: BurnConfig,
    },
    Convolve {
        /// the 3x3 taps, rows top to bottom
        kernel: [[f32; 3]; 3],
        /// one scale per band, and their count is the band count the
        /// convolution runs over
        #[serde(default = "identity_scales")]
        scales: Vec<f32>,
        #[serde(default = "identity_offsets")]
        offsets: Vec<f32>,
    },
    VecFilter {
        #[serde(rename = "where")]
        where_clause: String,
    },
    VecSchema {
        select: Option<Vec<String>>,
        #[serde(default)]
        drop: Vec<String>,
        #[serde(default)]
        rename: HashMap<String, String>,
        #[serde(default)]
        add: HashMap<String, Value>,
    },
    VecExpression {
        expressions: HashMap<String, String>,
    },
    /// intersect every feature with the polygons of a geojson file, and
    /// drop the ones the cut leaves empty
    VecClip {
        boundary: PathBuf,
    },
    /// inverse distance weighted gridding, points in and one raster band
    /// out. every field falls back to the element's own default
    Idw {
        power: Option<f64>,
        /// the search radius, in output pixels rather than map units, so
        /// every zoom greets a comparable neighbourhood
        radius_px: Option<f64>,
        /// cells reached by fewer points than this stay nodata
        min_points: Option<usize>,
    },
    // regularized spline with tension through all points of the source, with cells of `resolution` crs units
    Spline {
        tension: Option<f64>,
        smoothing: Option<f64>,
        resolution: Option<f64>,
    },
    // gdal_grid -a, points in and one raster band out, with radii in output pixels
    Grid(GridConfig),
    // contour lines every `interval` elevation units counted from `base`
    Contours {
        interval: f64,
        #[serde(default)]
        base: f64,
    },
    // a surface through contour lines and spot heights, `property` is the height of each
    HeightsFromContours {
        property: String,
    },
    // one polygon set per class code of a categorical raster
    Polygonize,
    // cells an observer sees, `radius` in the crs units of the chain before it
    Viewshed {
        observer: LonLat,
        height: f64,
        radius: f64,
    },
    FlowDirection {
        #[serde(default)]
        depressions: DepressionRouting,
    },
    FlowAccumulation {
        #[serde(default)]
        depressions: DepressionRouting,
        #[serde(default)]
        partition: FlowPartition,
    },
    Watershed {
        #[serde(default)]
        depressions: DepressionRouting,
    },
    StreamOrder {
        #[serde(default)]
        depressions: DepressionRouting,
        threshold: f64,
    },
    HeightAboveDrainage {
        threshold: f64,
    },
    // `threshold` in square metres
    StreamLines {
        threshold: f64,
    },
    StreamBasins {
        threshold: f64,
    },
    RaindropPath {
        start: LonLat,
        #[serde(default)]
        ends_at: RaindropEnd,
    },
    // distances and areas in metres
    BasinReport {
        outlet: LonLat,
        snap_metres: f64,
        threshold: f64,
        storm_depth_mm: Option<f64>,
        curve_number: Option<f64>,
    },
    WaterHollows {
        #[serde(default = "default_smallest_hollow_cubic_metres")]
        smallest_cubic_metres: f64,
    },
    HollowDepth {
        #[serde(default = "default_smallest_hollow_cubic_metres")]
        smallest_cubic_metres: f64,
    },
    CurveNumberRunoff {
        storm_depth_mm: f64,
        curve_numbers: Vec<ClassValue>,
    },
    ClassValues {
        values: Vec<ClassValue>,
    },
    Suitability(SuitabilityTables),
    BestAreas {
        smallest_square_metres: f64,
        lowest_score: Option<f64>,
        total_square_metres: Option<f64>,
    },
    FloodDepth {
        water_level: f64,
        starting_points: Vec<LonLat>,
    },
    CumulativeCost {
        starts: Vec<LonLat>,
    },
    WalkingTime {
        starts: Vec<LonLat>,
    },
    LeastCostPath {
        starts: Vec<LonLat>,
        destination: LonLat,
        #[serde(default)]
        minimize: TravelCostConfig,
    },
    // `fuel` is the layer with the classes of fuel, and the layer of the op has the heights
    FireSpreadRate {
        fuel: String,
        #[serde(flatten)]
        conditions: FireConditions,
    },
    FireArrivalTime {
        fuel: String,
        #[serde(flatten)]
        start: FireStart,
        hours: f64,
        #[serde(flatten)]
        conditions: FireConditions,
    },
    FirePath {
        fuel: String,
        #[serde(flatten)]
        start: FireStart,
        destination: LonLat,
        #[serde(flatten)]
        conditions: FireConditions,
    },
    LsFactor {
        #[serde(default = "default_longest_slope_metres")]
        longest_slope_metres: f64,
    },
    WetnessIndex,
    LandslideRain {
        #[serde(default = "default_soil_depth_metres")]
        soil_depth_metres: f64,
        #[serde(default = "default_soil_kilograms_per_cubic_metre")]
        soil_kilograms_per_cubic_metre: f64,
        #[serde(default = "default_friction_angle_degrees")]
        friction_angle_degrees: f64,
        #[serde(default = "default_cohesion_kilopascals")]
        cohesion_kilopascals: f64,
        #[serde(default = "default_conductivity_metres_per_day")]
        conductivity_metres_per_day: f64,
    },
    HorizonReport {
        point: LonLat,
        date: String,
    },
    // watt hours per square metre over one clear day, or its hours of direct sun
    SolarEnergy {
        date: String,
        #[serde(default = "default_linke_turbidity")]
        linke_turbidity: f64,
        #[serde(default = "default_albedo")]
        albedo: f64,
        #[serde(default)]
        output: SolarOutput,
    },
    // kilowatt hours per square metre over all days from the first date to the last
    SolarEnergyOfPeriod {
        first_date: String,
        last_date: String,
        #[serde(default = "default_linke_turbidity")]
        linke_turbidity: f64,
        #[serde(default = "default_albedo")]
        albedo: f64,
    },
    Runoff {
        rainfall_mm_per_hour: f64,
        infiltration_mm_per_hour: f64,
        duration_minutes: f64,
        roughness: f64,
    },
    GroundwaterLevel(GroundwaterConfig),
    // milligrams per litre
    GroundwaterPollution(PollutionConfig),
    // gdal_fillnodata -md and -si, the distance in pixels
    FillNodata {
        #[serde(default = "default_fill_maximum_distance")]
        maximum_distance: f64,
        #[serde(default)]
        smoothing_iterations: u32,
    },
    // gdal_sieve -st and -4 or -8
    Sieve {
        #[serde(default = "default_sieve_threshold")]
        threshold: u32,
        #[serde(default)]
        connectedness: ConnectednessConfig,
    },
    // the area in square metres
    Patches {
        #[serde(default)]
        connectedness: ConnectednessConfig,
        #[serde(default)]
        smallest_drawn_square_metres: f64,
    },
    // gdal_proximity -values, -distunits, -maxdist, -nodata, -use_input_nodata and -fixed-buf-val
    Proximity {
        #[serde(default)]
        values: Vec<f64>,
        #[serde(default)]
        distance_units: DistanceUnitsConfig,
        maximum_distance: Option<f64>,
        #[serde(default = "default_proximity_nodata")]
        nodata: f64,
        #[serde(default)]
        use_input_nodata: bool,
        fixed_buffer_value: Option<f64>,
    },
    Cast {
        dtype: String,
        nodata: Option<f64>,
    },
    ClipRaster {
        cutline: String,
        nodata: Option<f64>,
    },
    // points where a road crosses a stream that the dem blocks, both from geojson files in longitude and latitude
    BlockedCrossings {
        roads: PathBuf,
        road_property: Option<String>,
        streams: PathBuf,
        stream_property: Option<String>,
        #[serde(default = "default_road_width_metres")]
        road_width_metres: f64,
        #[serde(default = "default_least_dam_metres")]
        least_dam_metres: f64,
    },
    // the lines of a geojson file in longitude and latitude
    CarveLines {
        lines: PathBuf,
        width_property: Option<String>,
        #[serde(default)]
        least_width_metres: f64,
        #[serde(default)]
        extra_depth_metres: f64,
    },
    // the lines of a geojson file in longitude and latitude
    RaiseWalls {
        lines: PathBuf,
        width_property: Option<String>,
        #[serde(default)]
        least_width_metres: f64,
        top_metres: f64,
        top_measured_from: WallBase,
    },
    ColorRelief {
        color_file: PathBuf,
        #[serde(default)]
        selection: ColorSelectionConfig,
        range: Option<RangeConfig>,
    },
}

// `[7.3, 46.8]`, the order of geojson
#[derive(Debug, Clone, Copy, PartialEq, Deserialize, JsonSchema)]
#[serde(try_from = "[f64; 2]")]
#[schemars(extend("x-pick" = "point"))]
pub struct LonLat {
    pub longitude: f64,
    pub latitude: f64,
}

impl TryFrom<[f64; 2]> for LonLat {
    type Error = String;

    fn try_from([longitude, latitude]: [f64; 2]) -> Result<LonLat, String> {
        if longitude.abs() <= 180.0 && latitude.abs() <= 90.0 {
            return Ok(LonLat {
                longitude,
                latitude,
            });
        }
        Err(format!(
            "[{longitude}, {latitude}] is not a longitude from -180 to 180 and a latitude from -90 to 90"
        ))
    }
}

#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TravelCostConfig {
    #[default]
    Cost,
    WalkingTime,
}

impl From<TravelCostConfig> for TravelCost {
    fn from(named: TravelCostConfig) -> TravelCost {
        match named {
            TravelCostConfig::Cost => TravelCost::PerCrsUnit,
            TravelCostConfig::WalkingTime => TravelCost::WalkingTime,
        }
    }
}

pub(crate) fn cast_dtype(dtype: &str, nodata: Option<f64>) -> Result<Dtype, String> {
    let format = SampleFormat::from_name(dtype).filter(|format| format.fits_f64());
    let format = format.ok_or_else(|| {
        format!("cast dtype {dtype:?} is not one of u8, i8, u16, i16, u32, i32, f32, f64")
    })?;
    if format.integer_range().is_none() && nodata.is_some() {
        return Err(format!(
            "cast to {dtype} takes no nodata, NaN marks absent float cells"
        ));
    }
    Dtype::from_format(format, nodata).map_err(|e| e.to_string())
}

#[derive(Debug, Clone, Deserialize)]
#[serde(try_from = "CrsText")]
pub struct CrsConfig(pub Crs);

#[derive(Deserialize)]
#[serde(untagged)]
enum CrsText {
    Code(u32),
    Text(String),
}

impl TryFrom<CrsText> for CrsConfig {
    type Error = String;

    fn try_from(named: CrsText) -> Result<CrsConfig, String> {
        let crs = match named {
            CrsText::Code(code) => Crs::from_code_or_replacement(CrsCode::Epsg(code)),
            CrsText::Text(text) => Crs::parse(&text),
        };
        crs.map(CrsConfig).map_err(|e| e.to_string())
    }
}

/// one class a `reclassify` maps into: `min` inclusive, `max` exclusive,
/// and the value every cell between them becomes. a cell in no class
/// becomes nodata, which renders transparent
#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(title = "Class", description = "")]
pub struct ClassRange {
    #[schemars(title = "From")]
    pub min: f64,
    #[schemars(title = "To, not included")]
    pub max: f64,
    #[schemars(title = "New value")]
    pub value: f64,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClassValue {
    pub class: f64,
    pub value: f64,
}

impl ClassValue {
    pub const fn new(class: f64, value: f64) -> ClassValue {
        ClassValue { class, value }
    }
}

/// what a `rasterize` burns into every cell a feature covers: a constant
/// for every feature, `burn = { constant = 1.0 }`, or a numeric property
/// read per feature, `burn = { property = "depth" }`, features without it
/// being skipped
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BurnConfig {
    Constant(f64),
    Property(String),
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WallBase {
    Ground,
    SeaLevel,
}

impl WallBase {
    pub(crate) fn crest(self, top_metres: f64) -> Crest {
        match self {
            WallBase::Ground => Crest::AboveGround(top_metres),
            WallBase::SeaLevel => Crest::AboveSeaLevel(top_metres),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(try_from = "u8")]
pub enum ConnectednessConfig {
    #[default]
    Four,
    Eight,
}

impl TryFrom<u8> for ConnectednessConfig {
    type Error = String;

    fn try_from(neighbours: u8) -> Result<ConnectednessConfig, String> {
        match neighbours {
            4 => Ok(ConnectednessConfig::Four),
            8 => Ok(ConnectednessConfig::Eight),
            other => Err(format!("connectedness is 4 or 8, got {other}")),
        }
    }
}

impl From<ConnectednessConfig> for Connectedness {
    fn from(connectedness: ConnectednessConfig) -> Connectedness {
        match connectedness {
            ConnectednessConfig::Four => Connectedness::Four,
            ConnectednessConfig::Eight => Connectedness::Eight,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DistanceUnitsConfig {
    #[default]
    Pixels,
    Georeferenced,
}

impl From<DistanceUnitsConfig> for DistanceUnits {
    fn from(units: DistanceUnitsConfig) -> DistanceUnits {
        match units {
            DistanceUnitsConfig::Pixels => DistanceUnits::Pixels,
            DistanceUnitsConfig::Georeferenced => DistanceUnits::Georeferenced,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum FocalOpConfig {
    Mean,
    Median,
    Min,
    Max,
    // the diversity of the classes in the window
    Richness,
    Shannon,
    Simpson,
    Pielou,
}

/// the per-cell operation a `unary` op applies. `add` and `multiply` take
/// their constant, e.g. `op = { multiply = 2.0 }`
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UnaryOpConfig {
    Add(f64),
    Multiply(f64),
    Sqrt,
    Abs,
    Log,
}

/// one channel, values unchanged: what a convolve scales by when the
/// layer names nothing
fn default_max_samples_per_class() -> usize {
    5000
}

pub(crate) fn default_trees() -> u16 {
    100
}

pub(crate) fn default_max_samples() -> usize {
    10_000
}

pub(crate) fn default_largest_height_change() -> f64 {
    // the max_diff of whitebox's FeaturePreservingSmoothing
    0.5
}

pub(crate) fn default_road_width_metres() -> f64 {
    40.0
}

pub(crate) fn default_least_dam_metres() -> f64 {
    0.5
}

pub(crate) fn default_longest_slope_metres() -> f64 {
    // usda's rusle manual gives 400 feet as the length slopes usually do not exceed
    121.92
}

pub(crate) fn default_conductivity_metres_per_day() -> f64 {
    // the shalstab manual has 65 square metres a day for the whole soil of the oregon hills it was made for
    65.0
}

pub(crate) fn default_soil_depth_metres() -> f64 {
    1.0
}

pub(crate) fn default_soil_kilograms_per_cubic_metre() -> f64 {
    1600.0
}

pub(crate) fn default_friction_angle_degrees() -> f64 {
    // the shalstab manual takes 45 degrees in place of the 35 of loose soil when the cohesion is 0
    45.0
}

pub(crate) fn default_cohesion_kilopascals() -> f64 {
    0.0
}

pub(crate) fn default_smallest_hollow_cubic_metres() -> f64 {
    // left 1 to 80 hollows on four lidar tiles of 1 km2, with 80 to 98 % of the water where there was over 200 m3
    10.0
}

pub(crate) fn default_linke_turbidity() -> f64 {
    // r.sun documents a turbidity of 3 and an albedo of 0.2
    3.0
}

pub(crate) fn default_slope_position_flatness() -> f64 {
    // weiss 2001
    5.0
}

pub(crate) fn default_albedo() -> f64 {
    0.2
}

pub(crate) fn default_fill_maximum_distance() -> f64 {
    100.0
}

fn default_sieve_threshold() -> u32 {
    2
}

// GDALComputeProximity writes 65535 past the maximum distance when given no nodata and the output band has none
fn default_proximity_nodata() -> f64 {
    65535.0
}

fn identity_scales() -> Vec<f32> {
    vec![1.0]
}

fn identity_offsets() -> Vec<f32> {
    vec![0.0]
}

impl From<FocalOpConfig> for FocalOp {
    fn from(op: FocalOpConfig) -> FocalOp {
        match op {
            FocalOpConfig::Mean => FocalOp::Mean,
            FocalOpConfig::Median => FocalOp::Median,
            FocalOpConfig::Min => FocalOp::Min,
            FocalOpConfig::Max => FocalOp::Max,
            FocalOpConfig::Richness => FocalOp::Richness,
            FocalOpConfig::Shannon => FocalOp::Shannon,
            FocalOpConfig::Simpson => FocalOp::Simpson,
            FocalOpConfig::Pielou => FocalOp::Pielou,
        }
    }
}

impl From<UnaryOpConfig> for UnaryOp {
    fn from(op: UnaryOpConfig) -> UnaryOp {
        match op {
            UnaryOpConfig::Add(constant) => UnaryOp::Add(constant),
            UnaryOpConfig::Multiply(constant) => UnaryOp::Multiply(constant),
            UnaryOpConfig::Sqrt => UnaryOp::Sqrt,
            UnaryOpConfig::Abs => UnaryOp::Abs,
            UnaryOpConfig::Log => UnaryOp::Log,
        }
    }
}

impl From<BinaryOpConfig> for BinaryOp {
    fn from(op: BinaryOpConfig) -> BinaryOp {
        match op {
            BinaryOpConfig::Add => BinaryOp::Add,
            BinaryOpConfig::Subtract => BinaryOp::Subtract,
            BinaryOpConfig::Multiply => BinaryOp::Multiply,
            BinaryOpConfig::Divide => BinaryOp::Divide,
            BinaryOpConfig::Min => BinaryOp::Min,
            BinaryOpConfig::Max => BinaryOp::Max,
        }
    }
}

impl From<&BurnConfig> for Burn {
    fn from(burn: &BurnConfig) -> Burn {
        match burn {
            BurnConfig::Constant(value) => Burn::Constant(*value),
            BurnConfig::Property(name) => Burn::Property(name.clone()),
        }
    }
}

impl From<ValueKindConfig> for ValueKind {
    fn from(kind: ValueKindConfig) -> ValueKind {
        match kind {
            ValueKindConfig::Continuous => ValueKind::Continuous,
            ValueKindConfig::Categorical => ValueKind::Categorical,
            ValueKindConfig::Peak => ValueKind::Peak,
        }
    }
}

impl From<CompositeConfig> for Composite {
    fn from(c: CompositeConfig) -> Composite {
        match c {
            CompositeConfig::Latest => Composite::Latest,
            CompositeConfig::Mean => Composite::Mean,
            CompositeConfig::Median => Composite::Median,
            CompositeConfig::Min => Composite::Min,
            CompositeConfig::Max => Composite::Max,
            CompositeConfig::Percentile(percent) => Composite::Percentile(percent),
            CompositeConfig::StdDev => Composite::StdDev,
            CompositeConfig::Count => Composite::Count,
            CompositeConfig::GapFill {
                longest_gap_days,
                days_band,
            } => Composite::GapFill {
                longest_gap_days,
                days_band,
            },
        }
    }
}

impl Config {
    /// parse a layer file, or say what is wrong with it. the checks here
    /// are the ones a startup open would only reach after network work
    pub fn parse(text: &str) -> Result<Config, String> {
        let mut config: Config = toml::from_str(text).map_err(|e| e.to_string())?;
        for layer in &mut config.layers {
            layer
                .take_sun_from_scene()
                .map_err(|e| format!("layer {}: {e}", layer.name))?;
        }
        if config.layers.is_empty() {
            return Err("the layer file names no layers".into());
        }
        let mut seen = HashSet::new();
        for layer in &config.layers {
            if layer.name.is_empty() || layer.name.contains(['/', ' ']) {
                return Err(format!(
                    "layer name {:?} is not a url path segment",
                    layer.name
                ));
            }
            if !seen.insert(&layer.name) {
                return Err(format!("two layers are named {}", layer.name));
            }
            let named = |e: String| format!("layer {}: {e}", layer.name);
            check_days_band(layer).map_err(named)?;
            if let Some(work_area) = &layer.work_area {
                work_area.check().map_err(named)?;
            }
            match layer.shape().map_err(named)? {
                LayerShape::Single(source) => {
                    check_branch(source, &layer.ops).map_err(named)?;
                }
                LayerShape::Fanin(fanin, inputs) => {
                    if let FaninConfig::Onnx(onnx) = fanin {
                        check_onnx(onnx).map_err(named)?;
                    }
                    let input_trains = inputs.iter().any(|input| {
                        input.ops.iter().any(|op| {
                            matches!(
                                op,
                                OpConfig::Classifier { .. }
                                    | OpConfig::PrincipalComponents { .. }
                                    | OpConfig::KMeans { .. }
                                    | OpConfig::WaterMap(_)
                                    | OpConfig::AutomaticThreshold(_)
                                    | OpConfig::TopographicCorrection { .. }
                            )
                        })
                    });
                    if input_trains {
                        return Err(named(TRAINED_OP_IN_INPUT.into()));
                    }
                    for (i, input) in inputs.iter().enumerate() {
                        check_branch(&input.source, &input.ops)
                            .map_err(|e| named(format!("input {}: {e}", i + 1)))?;
                    }
                    check_ops(&layer.ops).map_err(named)?;
                }
            }
            let colours_before_the_end = layer.ops.iter().rev().skip(1).any(is_color_relief)
                || layer
                    .inputs
                    .iter()
                    .any(|input| input.ops.iter().any(is_color_relief));
            if colours_before_the_end {
                return Err(named(
                    "color_relief makes the png colours, so it is the layer's last op, after any fanin"
                        .into(),
                ));
            }
            layer.png_encoding().map_err(named)?;
            for op in layer.chain_ops() {
                match op {
                    OpConfig::ClipRaster { cutline, .. } => {
                        cutline_layer(&config.layers, cutline).map_err(named)?;
                    }
                    OpConfig::FireSpreadRate { fuel, .. }
                    | OpConfig::FireArrivalTime { fuel, .. }
                    | OpConfig::FirePath { fuel, .. } => {
                        class_layer(&config.layers, fuel).map_err(named)?;
                    }
                    OpConfig::TopographicCorrection { dem, classes, .. } => {
                        dem_layer(&config.layers, dem).map_err(named)?;
                        if let Some(classes) = classes {
                            class_layer(&config.layers, classes).map_err(named)?;
                        }
                    }
                    _ => {}
                }
            }
            let input_sources = layer.inputs.iter().map(|input| &input.source);
            for source in layer.source.iter().chain(input_sources) {
                if let Some(SensorSceneConfig {
                    ortho: OrthoConfig { dem: Some(dem), .. },
                    ..
                }) = source.sensor_scene().map_err(named)?
                {
                    dem_layer(&config.layers, dem).map_err(named)?;
                }
            }
        }
        Ok(config)
    }
}

impl LayerConfig {
    pub(crate) fn ends_in_a_days_band(&self) -> bool {
        self.source.as_ref().is_some_and(has_days_band)
            && !self
                .ops
                .iter()
                .any(|op| matches!(op, OpConfig::Bandmath { .. }))
    }
}

fn has_days_band(source: &SourceConfig) -> bool {
    matches!(
        source,
        SourceConfig::Stac {
            composite: Some(CompositeConfig::GapFill {
                days_band: true,
                ..
            }),
            ..
        }
    )
}

fn check_days_band(layer: &LayerConfig) -> Result<(), String> {
    let refused = |reader: &str| {
        format!(
            "{reader} reads every band as a measurement, and the last band of a gapfill composite \
             is the days to the nearest clear date, so set days_band = false beside \
             longest_gap_days, or pick one band with bandmath before {reader}"
        )
    };
    let after_ops = |mut days_band: bool, ops: &[OpConfig]| {
        for op in ops {
            let reader = match op {
                OpConfig::Bandmath { .. } => {
                    days_band = false;
                    continue;
                }
                OpConfig::Onnx(_) => "onnx",
                OpConfig::Classifier { .. } => "classifier",
                OpConfig::PrincipalComponents { .. } => "pca",
                OpConfig::KMeans { .. } => "kmeans",
                OpConfig::TopographicCorrection { .. } => "topographic_correction",
                OpConfig::MeanShift { .. } => "mean_shift",
                _ => continue,
            };
            if days_band {
                return Err(refused(reader));
            }
        }
        Ok(days_band)
    };
    let mut days_band = layer.source.as_ref().is_some_and(has_days_band);
    for input in &layer.inputs {
        days_band |= after_ops(has_days_band(&input.source), &input.ops)?;
    }
    match &layer.fanin {
        Some(FaninConfig::Onnx(_)) if days_band => return Err(refused("onnx")),
        Some(FaninConfig::Pansharpen) if days_band => return Err(refused("pansharpen")),
        _ => {}
    }
    after_ops(days_band, &layer.ops).map(|_| ())
}

fn is_color_relief(op: &OpConfig) -> bool {
    matches!(op, OpConfig::ColorRelief { .. })
}

pub(crate) const COG_NEEDS_ONE_LOCATION: &str = "the cog source names exactly one of path and url";

pub(crate) const SENTINEL1_NEEDS_ONE_LOCATION: &str =
    "the sentinel1 source names exactly one of path, url and item";

pub(crate) const COPC_NEEDS_ONE_LOCATION: &str =
    "the copc source names exactly one of path and url";

pub(crate) const FLATGEOBUF_NEEDS_ONE_LOCATION: &str =
    "the flatgeobuf source names exactly one of path and url";

pub(crate) const ESRIJSON_NEEDS_ONE_LOCATION: &str =
    "the esrijson source names exactly one of path and url";

pub(crate) const GEOPARQUET_NEEDS_ONE_LOCATION: &str =
    "the geoparquet source names exactly one of path and url";

pub(crate) const GEOPARQUET_NOT_BUILT: &str = "geoparquet needs a geoplumb built with the geoparquet feature, \
     this one was built without it";

pub(crate) const POSTGIS_NEEDS_ONE_QUERY: &str =
    "the postgis source names exactly one of table and sql";

pub(crate) const ZARR_NEEDS_ONE_LOCATION: &str =
    "the zarr source names exactly one of path and url";
pub(crate) const NETCDF_NEEDS_ONE_LOCATION: &str =
    "the netcdf source names exactly one of path and url";

pub(crate) const TRAINED_OP_IN_INPUT: &str = "classifier, pca, kmeans, water_map, automatic_threshold and topographic_correction train on the layer's chain, so they go in the layer's own ops, after the fanin";

pub(crate) const ONNX_NOT_BUILT: &str =
    "an onnx model needs a server built with the onnx feature, this one was built without it";

pub(crate) const BOXES_NEED_OUTPUTS: &str =
    "output = \"boxes\" needs box_outputs = { boxes = .., scores = .., labels = .. }";

pub(crate) const BOXES_NEED_A_THRESHOLD: &str =
    "output = \"boxes\" needs a threshold, the lowest score a box is kept at";

pub(crate) const CUDA_NOT_BUILT: &str =
    "provider = \"cuda\" needs a server built with the cuda feature, this one was built without it";

pub(crate) fn uses_cuda(layers: &[LayerConfig]) -> bool {
    let mut models = layers.iter().flat_map(|layer| {
        let fanin_model = match &layer.fanin {
            Some(FaninConfig::Onnx(onnx)) => Some(onnx.as_ref()),
            _ => None,
        };
        let op_models = layer
            .ops
            .iter()
            .chain(layer.inputs.iter().flat_map(|input| &input.ops))
            .filter_map(|op| match op {
                OpConfig::Onnx(onnx) => Some(onnx),
                _ => None,
            });
        fanin_model.into_iter().chain(op_models)
    });
    models.any(|onnx| matches!(onnx.provider, ProviderConfig::Cuda))
}

fn check_onnx(onnx: &OnnxConfig) -> Result<(), String> {
    match (
        onnx.output,
        &onnx.box_outputs,
        onnx.threshold,
        &onnx.model_output,
    ) {
        (ModelOutputConfig::Values, _, Some(_), _) => {
            return Err("an onnx threshold applies to output = \"classes\" or \"boxes\"".into());
        }
        (ModelOutputConfig::Boxes, None, _, _) => return Err(BOXES_NEED_OUTPUTS.into()),
        (ModelOutputConfig::Boxes, _, None, _) => return Err(BOXES_NEED_A_THRESHOLD.into()),
        (ModelOutputConfig::Boxes, _, _, Some(_)) => {
            return Err(
                "model_output names the output a raster comes from, boxes take box_outputs".into(),
            );
        }
        (ModelOutputConfig::Classes | ModelOutputConfig::Values, Some(_), _, _) => {
            return Err("box_outputs applies to output = \"boxes\"".into());
        }
        _ => {}
    }
    if cfg!(not(feature = "onnx")) {
        return Err(ONNX_NOT_BUILT.into());
    }
    if matches!(onnx.provider, ProviderConfig::Cuda) && cfg!(not(feature = "cuda")) {
        return Err(CUDA_NOT_BUILT.into());
    }
    Ok(())
}

pub(crate) fn grids_points(op: &OpConfig) -> bool {
    matches!(
        op,
        OpConfig::Idw { .. } | OpConfig::Spline { .. } | OpConfig::Grid(_)
    )
}

pub(crate) fn grids_contours(op: &OpConfig) -> bool {
    matches!(op, OpConfig::HeightsFromContours { .. })
}

/// what one source and the chain over it have to satisfy before the layer
/// can serve tiles
fn check_branch(source: &SourceConfig, ops: &[OpConfig]) -> Result<(), String> {
    match source {
        SourceConfig::Stac { assets, .. } if assets.is_empty() => {
            return Err("stac source names no assets".into());
        }
        SourceConfig::Stac {
            poll_seconds: Some(0),
            ..
        } => {
            return Err(
                "a stac source polls at least every second, poll_seconds = 0 never waits".into(),
            );
        }
        SourceConfig::Stac { .. } => {
            let search = source.stac_search().expect("a stac source has a search");
            search.asset_value_kinds().map_err(|e| e.to_string())?;
            search.searched_time(None).map_err(|e| e.to_string())?;
        }
        SourceConfig::Cog { path, url, .. } if path.is_some() == url.is_some() => {
            return Err(COG_NEEDS_ONE_LOCATION.into());
        }
        SourceConfig::Cog {
            poll_seconds: Some(0),
            ..
        } => {
            return Err("a cog polls at least every second, poll_seconds = 0 never waits".into());
        }
        SourceConfig::Cog {
            rpc: Some(_),
            url: Some(_),
            ..
        } => {
            return Err(
                "an rpc cog reads the .RPB or _RPC.TXT beside the image, so it takes a path".into(),
            );
        }
        SourceConfig::Cog {
            rpc: Some(_),
            poll_seconds: Some(_),
            ..
        } => {
            return Err("an rpc cog is not polled, its grid is fixed at startup".into());
        }
        SourceConfig::Cog {
            rpc: Some(rpc),
            value_kind,
            ..
        }
        | SourceConfig::Dimap {
            rpc, value_kind, ..
        }
        | SourceConfig::Til {
            rpc, value_kind, ..
        } => rpc.check("rpc", *value_kind)?,
        SourceConfig::Sentinel1 {
            polarisations,
            ortho,
            value_kind,
            ..
        } => {
            let repeated = polarisations
                .iter()
                .enumerate()
                .any(|(index, polarisation)| polarisations[..index].contains(polarisation));
            if polarisations.is_empty() || repeated {
                return Err(
                    "polarisations names each polarisation of the sentinel1 source once, such as [\"VV\", \"VH\"]"
                        .into(),
                );
            }
            ortho.check("ortho", *value_kind)?
        }
        SourceConfig::Las { .. } if !ops.iter().any(grids_points) => {
            return Err("the las source has no idw, spline or grid op and hands \
                        points to a png encoder that wants pixels"
                .into());
        }
        SourceConfig::Copc { path, url, .. } if path.is_some() == url.is_some() => {
            return Err(COPC_NEEDS_ONE_LOCATION.into());
        }
        SourceConfig::Copc { .. } if !ops.iter().any(grids_points) => {
            return Err("the copc source has no idw, spline or grid op and hands \
                        points to a png encoder that wants pixels"
                .into());
        }
        SourceConfig::Flatgeobuf { path, url, .. } if path.is_some() == url.is_some() => {
            return Err(FLATGEOBUF_NEEDS_ONE_LOCATION.into());
        }
        SourceConfig::Esrijson { path, url, .. } if path.is_some() == url.is_some() => {
            return Err(ESRIJSON_NEEDS_ONE_LOCATION.into());
        }
        SourceConfig::Geoparquet { .. } if cfg!(not(feature = "geoparquet")) => {
            return Err(GEOPARQUET_NOT_BUILT.into());
        }
        SourceConfig::Geoparquet { path, url, .. } if path.is_some() == url.is_some() => {
            return Err(GEOPARQUET_NEEDS_ONE_LOCATION.into());
        }
        SourceConfig::Netcdf { path, url, .. } if path.is_some() == url.is_some() => {
            return Err(NETCDF_NEEDS_ONE_LOCATION.into());
        }
        SourceConfig::Netcdf {
            datetime: Some(datetime),
            ..
        } => {
            TimeInterval::parse(datetime).map_err(|e| format!("netcdf datetime: {e}"))?;
        }
        SourceConfig::Zarr { path, url, .. } if path.is_some() == url.is_some() => {
            return Err(ZARR_NEEDS_ONE_LOCATION.into());
        }
        SourceConfig::Zarr {
            datetime: Some(datetime),
            ..
        } => {
            TimeInterval::parse(datetime).map_err(|e| format!("zarr datetime: {e}"))?;
        }
        SourceConfig::Postgis { table, sql, .. } if table.is_some() == sql.is_some() => {
            return Err(POSTGIS_NEEDS_ONE_QUERY.into());
        }
        SourceConfig::Grib { message: 0, .. } => {
            return Err("grib messages count from 1".into());
        }
        _ => {}
    }
    check_ops(ops)
}

fn check_ops(ops: &[OpConfig]) -> Result<(), String> {
    for op in ops {
        match op {
            OpConfig::Onnx(onnx) => check_onnx(onnx)?,
            OpConfig::Classifier { resolution, .. }
            | OpConfig::PrincipalComponents { resolution, .. }
            | OpConfig::KMeans { resolution, .. }
            | OpConfig::WaterMap(ThresholdTraining { resolution, .. })
            | OpConfig::AutomaticThreshold(ThresholdTraining { resolution, .. })
            | OpConfig::TopographicCorrection { resolution, .. }
                if !(resolution.is_finite() && *resolution > 0.0) =>
            {
                return Err(format!(
                    "classifier, pca, kmeans, water_map, automatic_threshold and topographic_correction need a positive resolution, got {resolution}"
                ));
            }
            OpConfig::Classifier {
                max_samples_per_class: 0,
                ..
            } => {
                return Err("classifier needs a max_samples_per_class above zero".into());
            }
            OpConfig::Classifier { trees: 0, .. } => {
                return Err("classifier needs at least one tree".into());
            }
            OpConfig::TopographicCorrection {
                sun_zenith,
                sun_azimuth,
                ..
            } if sun_zenith.is_some() != sun_azimuth.is_some() => {
                return Err(
                    "topographic_correction takes sun_zenith and sun_azimuth together".into(),
                );
            }
            OpConfig::PrincipalComponents { components: 0, .. } => {
                return Err("pca needs at least one component".into());
            }
            OpConfig::KMeans { clusters, .. } if !(2..=255).contains(clusters) => {
                return Err(format!("kmeans takes 2 to 255 clusters, got {clusters}"));
            }
            OpConfig::KMeans {
                clusters,
                max_samples,
                ..
            } if max_samples < clusters => {
                return Err(format!(
                    "kmeans needs a max_samples of at least its {clusters} clusters, got {max_samples}"
                ));
            }
            OpConfig::Convolve {
                scales, offsets, ..
            } if scales.len() != offsets.len() => {
                return Err(format!(
                    "convolve names {} scales against {} offsets",
                    scales.len(),
                    offsets.len()
                ));
            }
            OpConfig::VecClip { boundary } => {
                read_boundary(boundary)?;
            }
            OpConfig::Idw {
                radius_px: Some(radius),
                ..
            } if !(radius.is_finite() && *radius > 0.0) => {
                return Err(format!("idw needs a positive radius_px, got {radius}"));
            }
            OpConfig::Spline {
                tension,
                smoothing,
                resolution,
            } => {
                spline_element(*tension, *smoothing, *resolution)?;
            }
            OpConfig::Grid(grid) => {
                grid_element(*grid)?;
            }
            OpConfig::Cast { dtype, nodata } => {
                cast_dtype(dtype, *nodata)?;
            }
            OpConfig::ColorRelief {
                color_file,
                selection,
                range,
            } => {
                color_relief(color_file, *selection, *range)?;
            }
            _ => {}
        }
    }
    Ok(())
}

fn read_color_file(path: &Path) -> Result<ColorFile, String> {
    let named = |e: String| format!("color file {}: {e}", path.display());
    let text = std::fs::read_to_string(path).map_err(|e| named(e.to_string()))?;
    ColorFile::parse(&text).map_err(|e| named(e.to_string()))
}

pub(crate) fn spline_element(
    tension: Option<f64>,
    smoothing: Option<f64>,
    resolution: Option<f64>,
) -> Result<Spline, String> {
    let settings = SplineSettings::new(
        tension.unwrap_or(SplineSettings::DEFAULT_TENSION),
        smoothing.unwrap_or(SplineSettings::DEFAULT_SMOOTHING),
    )
    .map_err(|e| e.to_string())?;
    Spline::new(settings, resolution).map_err(|e| e.to_string())
}

pub(crate) fn grid_element(grid: GridConfig) -> Result<Box<dyn Transform>, String> {
    let point_grid = |algorithm| -> Result<Box<dyn Transform>, String> {
        Ok(Box::new(
            PointGrid::new(algorithm).map_err(|e| e.to_string())?,
        ))
    };
    match grid {
        GridConfig::Invdist {
            power,
            radius_pixels,
            minimum_points,
        } => {
            let default = IdwGrid::default();
            let radius_px = radius_pixels.unwrap_or(default.radius_px);
            if !(radius_px.is_finite() && radius_px > 0.0) {
                return Err(format!(
                    "grid radius_pixels has to be positive, got {radius_px}"
                ));
            }
            Ok(Box::new(IdwGrid {
                power: power.unwrap_or(default.power),
                radius_px,
                min_points: minimum_points.unwrap_or(default.min_points),
            }))
        }
        GridConfig::Invdistnn {
            power,
            smoothing_pixels,
            radius_pixels,
            maximum_points,
            minimum_points,
        } => point_grid(GridAlgorithm::InverseDistanceNearest {
            power,
            smoothing_pixels,
            radius_pixels,
            maximum_points,
            minimum_points,
        }),
        GridConfig::Nearest {
            x_radius_pixels,
            y_radius_pixels,
            angle_degrees,
        } => point_grid(GridAlgorithm::Nearest(SearchEllipse {
            x_radius_pixels,
            y_radius_pixels,
            angle_degrees,
        })),
        GridConfig::Average {
            x_radius_pixels,
            y_radius_pixels,
            angle_degrees,
            minimum_points,
        } => point_grid(GridAlgorithm::Average {
            search: SearchEllipse {
                x_radius_pixels,
                y_radius_pixels,
                angle_degrees,
            },
            minimum_points,
        }),
        GridConfig::Linear {
            radius_pixels,
            triangulation_margin_pixels,
        } => point_grid(GridAlgorithm::Linear {
            radius_pixels,
            triangulation_margin_pixels,
        }),
    }
}

pub(crate) fn color_relief(
    color_file: &Path,
    selection: ColorSelectionConfig,
    range: Option<RangeConfig>,
) -> Result<ColorRelief, String> {
    let range = range.map(|range| ValueRange {
        min: range.min,
        max: range.max,
    });
    ColorRelief::new(read_color_file(color_file)?, selection.into(), range)
        .map_err(|e| format!("color file {}: {e}", color_file.display()))
}

/// the polygons a `vec_clip` cuts against, every one the file holds joined
/// into the single boundary the element takes. a clip intersects areas, so
/// a file holding anything else has nothing to cut with
pub fn read_boundary(path: &Path) -> Result<MultiPolygon, String> {
    let named = |e: String| format!("clip boundary {}: {e}", path.display());
    let text = std::fs::read_to_string(path).map_err(|e| named(e.to_string()))?;
    let collection = topoi_core::geojson::read_geojson(&text).map_err(|e| named(e.to_string()))?;
    let mut polygons = Vec::new();
    for feature in &collection.features {
        match &feature.geometry {
            Some(FeatureGeometry::Polygon(polygon)) => polygons.push(polygon.clone()),
            Some(FeatureGeometry::MultiPolygon(multi)) => {
                polygons.extend(multi.polygons().iter().cloned())
            }
            other => {
                return Err(named(format!(
                    "a boundary takes polygons, this holds {}",
                    geometry_kind(other)
                )));
            }
        }
    }
    if polygons.is_empty() {
        return Err(named("the file holds no polygons".into()));
    }
    Ok(MultiPolygon::new(polygons))
}

pub(crate) fn dem_layer<'a>(
    layer_file: &'a [LayerConfig],
    name: &str,
) -> Result<&'a LayerConfig, String> {
    let dem = layer_file
        .iter()
        .find(|layer| layer.name == name)
        .ok_or_else(|| {
            format!("a source or op names the dem layer {name}, which the file does not hold")
        })?;
    // SensorOrtho reads the DEM source at startup for its grid, and those cells must be the ones it pulls
    let source = match dem.shape()? {
        LayerShape::Single(source) if dem.ops.is_empty() && dem.work_area.is_none() => source,
        _ => {
            return Err(format!(
                "the dem layer {name} must be one source with no op and no work_area, as the layer over it reads that source"
            ));
        }
    };
    if source.sensor_scene()?.is_some() {
        return Err(format!("the dem layer {name} is a satellite image itself"));
    }
    Ok(dem)
}

pub(crate) fn cutline_layer<'a>(
    layer_file: &'a [LayerConfig],
    name: &str,
) -> Result<&'a LayerConfig, String> {
    let cutline = layer_file
        .iter()
        .find(|layer| layer.name == name)
        .ok_or_else(|| {
            format!("clip_raster names the cutline layer {name}, which the file does not hold")
        })?;
    if cutline
        .chain_ops()
        .any(|op| matches!(op, OpConfig::ClipRaster { .. }))
    {
        return Err(format!(
            "the cutline layer {name} has a clip_raster of its own, and a cutline is read without one"
        ));
    }
    Ok(cutline)
}

pub(crate) fn class_layer<'a>(
    layer_file: &'a [LayerConfig],
    name: &str,
) -> Result<&'a LayerConfig, String> {
    let classes = layer_file
        .iter()
        .find(|layer| layer.name == name)
        .ok_or_else(|| {
            format!("an op names the class layer {name}, which the file does not hold")
        })?;
    if classes.chain_ops().any(|op| {
        matches!(
            op,
            OpConfig::ClipRaster { .. }
                | OpConfig::TopographicCorrection { .. }
                | OpConfig::FireSpreadRate { .. }
                | OpConfig::FireArrivalTime { .. }
                | OpConfig::FirePath { .. }
        )
    }) {
        return Err(format!(
            "the class layer {name} has a clip_raster or another op that reads a second layer, and classes are read without either"
        ));
    }
    Ok(classes)
}

pub(crate) fn geometry_kind(geometry: &Option<FeatureGeometry>) -> &'static str {
    match geometry {
        None => "a feature with no geometry",
        Some(FeatureGeometry::Point(_)) => "a point",
        Some(FeatureGeometry::LineString(_)) => "a linestring",
        Some(FeatureGeometry::MultiPoint(_)) => "a multipoint",
        Some(FeatureGeometry::MultiLineString(_)) => "a multilinestring",
        Some(FeatureGeometry::GeometryCollection(_)) => "a geometry collection",
        Some(FeatureGeometry::Polygon(_)) | Some(FeatureGeometry::MultiPolygon(_)) => "a polygon",
    }
}

impl LayerConfig {
    fn take_sun_from_scene(&mut self) -> Result<(), String> {
        let has_no_angles = |op: &OpConfig| {
            matches!(
                op,
                OpConfig::TopographicCorrection {
                    sun_zenith: None,
                    sun_azimuth: None,
                    ..
                }
            )
        };
        if !self.ops.iter().any(has_no_angles) {
            return Ok(());
        }
        let input_sources = self.inputs.iter_mut().map(|input| &mut input.source);
        for source in self.source.iter_mut().chain(input_sources) {
            let SourceConfig::Stac {
                needs_one_sun_position,
                ..
            } = source
            else {
                return Err(
                    "topographic_correction needs sun_zenith and sun_azimuth, only a stac source has the sun's angles"
                        .into(),
                );
            };
            *needs_one_sun_position = true;
        }
        Ok(())
    }

    pub fn poll_seconds(&self, layer_file: &[LayerConfig]) -> Option<u64> {
        let named_layers = self.chain_ops().flat_map(|op| match op {
            OpConfig::ClipRaster { cutline, .. } => [cutline_layer(layer_file, cutline).ok(), None],
            OpConfig::FireSpreadRate { fuel, .. }
            | OpConfig::FireArrivalTime { fuel, .. }
            | OpConfig::FirePath { fuel, .. } => [class_layer(layer_file, fuel).ok(), None],
            OpConfig::TopographicCorrection { dem, classes, .. } => {
                let classes = classes.as_deref();
                [
                    dem_layer(layer_file, dem).ok(),
                    classes.and_then(|classes| class_layer(layer_file, classes).ok()),
                ]
            }
            _ => [None, None],
        });
        std::iter::once(self)
            .chain(named_layers.flatten())
            .flat_map(|layer| {
                let inputs = layer.inputs.iter().map(|input| &input.source);
                layer.source.iter().chain(inputs)
            })
            .filter_map(|source| match source {
                SourceConfig::Cog { poll_seconds, .. }
                | SourceConfig::Stac { poll_seconds, .. } => *poll_seconds,
                _ => None,
            })
            .min()
    }

    fn chain_ops(&self) -> impl Iterator<Item = &OpConfig> {
        self.inputs
            .iter()
            .flat_map(|input| &input.ops)
            .chain(&self.ops)
    }

    /// the layer's source side, or what the file got wrong naming it
    pub fn shape(&self) -> Result<LayerShape<'_>, String> {
        match (&self.source, &self.fanin) {
            (Some(_), Some(_)) => {
                Err("names a fanin beside a source, a fanin joins `input` entries".into())
            }
            (Some(_), None) if !self.inputs.is_empty() => {
                Err("names both a source and inputs, a layer takes one or the other".into())
            }
            (Some(source), None) => Ok(LayerShape::Single(source)),
            (None, Some(_)) if self.inputs.is_empty() => {
                Err("names a fanin with no inputs to join".into())
            }
            (None, Some(fanin)) => {
                fanin.check_input_count(self.inputs.len())?;
                Ok(LayerShape::Fanin(fanin, &self.inputs))
            }
            (None, None) => Err("names neither a source nor inputs".into()),
        }
    }

    /// the value range the png encoding stretches over: the layer's own
    /// `gray` where it names one, else the range of the last op that fixes
    /// one. a reclassify leaves class numbers and a rasterize leaves burned
    /// values and an idw leaves interpolated point heights, which no op
    /// range covers, so from there on only the layer can say what to
    /// stretch over. a fan-in layer starts with no range at all, the input
    /// chains not carrying one across the join
    pub fn gray_range(&self) -> Result<(f64, f64), String> {
        if let Some(gray) = self.gray {
            return Ok((gray.min, gray.max));
        }
        let mut range = match (&self.source, &self.fanin) {
            (Some(_), _) => Some(DEFAULT_GRAY),
            (None, Some(FaninConfig::Onnx(onnx))) => onnx.gray_range(),
            (None, _) => None,
        };
        for op in &self.ops {
            range = match op {
                OpConfig::Bandmath { min, max, .. } => Some((*min, *max)),
                OpConfig::Slope { unit } => Some(match unit {
                    SlopeUnit::Degrees => DEGREES_GRAY,
                    SlopeUnit::Percent => PERCENT_GRAY,
                }),
                OpConfig::Aspect => Some(ASPECT_GRAY),
                OpConfig::Viewshed { .. } => Some(VIEWSHED_GRAY),
                OpConfig::Suitability(_) => Some(SUITABILITY_GRAY),
                OpConfig::Contours { .. }
                | OpConfig::Polygonize
                | OpConfig::Patches { .. }
                | OpConfig::BasinReport { .. }
                | OpConfig::StreamLines { .. }
                | OpConfig::StreamBasins { .. }
                | OpConfig::RaindropPath { .. }
                | OpConfig::BestAreas { .. }
                | OpConfig::WaterHollows { .. }
                | OpConfig::HorizonReport { .. }
                | OpConfig::FirePath { .. }
                | OpConfig::BlockedCrossings { .. }
                | OpConfig::LeastCostPath { .. } => Some(DEFAULT_GRAY),
                OpConfig::Onnx(onnx) => onnx.gray_range(),
                OpConfig::Reclassify { .. }
                | OpConfig::Classifier { .. }
                | OpConfig::PrincipalComponents { .. }
                | OpConfig::KMeans { .. }
                | OpConfig::WaterMap(_)
                | OpConfig::AutomaticThreshold(_)
                | OpConfig::TasseledCap { .. }
                | OpConfig::PlantWaterUse { .. }
                | OpConfig::TopographicCorrection { .. }
                | OpConfig::Rasterize { .. }
                | OpConfig::HeightsFromContours { .. }
                | OpConfig::Idw { .. }
                | OpConfig::Spline { .. }
                | OpConfig::Grid(_)
                | OpConfig::FlowDirection { .. }
                | OpConfig::FlowAccumulation { .. }
                | OpConfig::Watershed { .. }
                | OpConfig::StreamOrder { .. }
                | OpConfig::HeightAboveDrainage { .. }
                | OpConfig::CurveNumberRunoff { .. }
                | OpConfig::ClassValues { .. }
                | OpConfig::FloodDepth { .. }
                | OpConfig::HollowDepth { .. }
                | OpConfig::CumulativeCost { .. }
                | OpConfig::WalkingTime { .. }
                | OpConfig::FireSpreadRate { .. }
                | OpConfig::FireArrivalTime { .. }
                | OpConfig::Geomorphon { .. }
                | OpConfig::ForestFragmentation { .. }
                | OpConfig::SlopePosition { .. }
                | OpConfig::LargestDeviation { .. }
                | OpConfig::HeightPercentile { .. }
                | OpConfig::ProfileCurvature { .. }
                | OpConfig::TangentialCurvature { .. }
                | OpConfig::ValleyFlatness
                | OpConfig::LsFactor { .. }
                | OpConfig::WetnessIndex
                | OpConfig::LandslideRain { .. }
                | OpConfig::SolarEnergy { .. }
                | OpConfig::SolarEnergyOfPeriod { .. }
                | OpConfig::Runoff { .. }
                | OpConfig::GroundwaterLevel(_)
                | OpConfig::GroundwaterPollution(_)
                | OpConfig::Ruggedness { .. }
                | OpConfig::TopographicPosition
                | OpConfig::Roughness
                | OpConfig::Trend { .. }
                | OpConfig::Texture { .. }
                | OpConfig::Proximity { .. }
                | OpConfig::ColorRelief { .. } => None,
                OpConfig::Hillshade { .. }
                | OpConfig::FillNodata { .. }
                | OpConfig::Sieve { .. }
                | OpConfig::Focal { .. }
                | OpConfig::Despeckle(_)
                | OpConfig::MeanShift { .. }
                | OpConfig::SmoothTerrain { .. }
                | OpConfig::Mask { .. }
                | OpConfig::Cast { .. }
                | OpConfig::ClipRaster { .. }
                | OpConfig::CarveLines { .. }
                | OpConfig::RaiseWalls { .. }
                | OpConfig::Unary { .. }
                | OpConfig::Convolve { .. }
                | OpConfig::VecFilter { .. }
                | OpConfig::VecSchema { .. }
                | OpConfig::VecExpression { .. }
                | OpConfig::VecClip { .. } => range,
            };
        }
        range.ok_or_else(|| match self.source {
            Some(_) => "the ops end in values no op range covers, so the layer needs its own \
                        gray = { min = .., max = .. }"
                .into(),
            None => "a fan-in layer takes no range from its inputs, so it needs its own \
                     gray = { min = .., max = .. } unless an op after the fanin fixes one"
                .to_string(),
        })
    }

    pub fn png_encoding(&self) -> Result<PngEncoding, String> {
        let ends_in_color_relief = self.ops.last().is_some_and(is_color_relief);
        let names_png_colouring = self.gray.is_some() || self.ramp.is_some();
        if ends_in_color_relief && names_png_colouring {
            return Err(
                "the chain ends in color_relief, whose colours are the png, \
                        so the layer takes no gray or ramp"
                    .into(),
            );
        }
        if ends_in_color_relief {
            return Ok(PngEncoding::Rgba);
        }
        match (&self.ramp, self.gray) {
            (Some(_), Some(_)) => Err("names both gray and ramp, a png takes one".into()),
            (Some(path), None) => {
                let color_file = read_color_file(path)?;
                if color_file.has_percent_stops() {
                    return Err(format!(
                        "ramp {}: percent stops need a min and max, which only a \
                         color_relief op takes",
                        path.display()
                    ));
                }
                ColorRelief::new(color_file, ColorSelection::Interpolate, None)
                    .map(PngEncoding::Ramp)
                    .map_err(|e| e.to_string())
            }
            (None, _) => self
                .gray_range()
                .map(|(min, max)| PngEncoding::Gray { min, max }),
        }
    }
}

impl FaninConfig {
    fn check_input_count(&self, count: usize) -> Result<(), String> {
        match self {
            FaninConfig::Mosaic if count < 2 => Err(format!(
                "mosaic joins two or more inputs, the layer names {count}"
            )),
            FaninConfig::Combine { .. } if count < 2 => Err(format!(
                "combine joins two or more inputs, the layer names {count}"
            )),
            FaninConfig::Pansharpen if count != 2 => Err(format!(
                "pansharpen joins a panchromatic and a multispectral input, the layer names {count}"
            )),
            FaninConfig::Onnx(_) if count < 2 => Err(format!(
                "an onnx fanin joins two or more inputs, the layer names {count}, \
                 and a model with one input goes in the chain as an op"
            )),
            _ => Ok(()),
        }
    }
}

pub struct SensorSceneConfig<'a> {
    pub product: SceneProduct,
    pub value_kind: ValueKindConfig,
    pub nodata: Option<f64>,
    pub toa_reflectance: bool,
    pub ortho: &'a OrthoConfig,
}

impl SourceConfig {
    pub fn sensor_scene(&self) -> Result<Option<SensorSceneConfig<'_>>, String> {
        let scene = match self {
            SourceConfig::Cog {
                path: Some(path),
                value_kind,
                nodata,
                rpc: Some(rpc),
                ..
            } => SensorSceneConfig {
                product: SceneProduct::GeoTiff(path.clone()),
                value_kind: *value_kind,
                nodata: *nodata,
                toa_reflectance: false,
                ortho: rpc,
            },
            SourceConfig::Dimap {
                path,
                value_kind,
                nodata,
                toa_reflectance,
                rpc,
            } => SensorSceneConfig {
                product: SceneProduct::Dimap(path.clone()),
                value_kind: *value_kind,
                nodata: *nodata,
                toa_reflectance: *toa_reflectance,
                ortho: rpc,
            },
            SourceConfig::Til {
                path,
                value_kind,
                nodata,
                toa_reflectance,
                rpc,
            } => SensorSceneConfig {
                product: SceneProduct::Til(path.clone()),
                value_kind: *value_kind,
                nodata: *nodata,
                toa_reflectance: *toa_reflectance,
                ortho: rpc,
            },
            SourceConfig::Sentinel1 {
                path,
                url,
                item,
                sas_token,
                orbit,
                polarisations,
                calibration,
                remove_noise,
                value_kind,
                ortho,
            } => SensorSceneConfig {
                product: SceneProduct::Sentinel1(Sentinel1Scene {
                    location: match (path.clone(), url.clone(), item.clone()) {
                        (Some(path), None, None) if sas_token.is_none() => {
                            ProductLocation::Directory(path)
                        }
                        (Some(_), None, None) => {
                            return Err("sas_token is for a url or an item, not a path".into());
                        }
                        (None, Some(url), None) => ProductLocation::Url {
                            url,
                            sas_token: sas_token.clone().map(SasTokenService::from),
                        },
                        (None, None, Some(url)) => ProductLocation::StacItem {
                            url,
                            sas_token: sas_token.clone().map(SasTokenService::from),
                        },
                        _ => return Err(SENTINEL1_NEEDS_ONE_LOCATION.into()),
                    },
                    bands: Sentinel1Bands {
                        polarisations: polarisations.clone(),
                        backscatter: (*calibration).into(),
                        remove_noise: *remove_noise,
                    },
                    orbit: orbit.clone(),
                }),
                value_kind: *value_kind,
                nodata: None,
                toa_reflectance: false,
                ortho,
            },
            _ => return Ok(None),
        };
        Ok(Some(scene))
    }

    /// the search a stac layer opens with, `None` for any other kind
    pub fn stac_search(&self) -> Option<StacSearch> {
        match self {
            SourceConfig::Cog { .. }
            | SourceConfig::Dimap { .. }
            | SourceConfig::Til { .. }
            | SourceConfig::Sentinel1 { .. }
            | SourceConfig::Sentinel2 { .. }
            | SourceConfig::Geojson { .. }
            | SourceConfig::Gpkg { .. }
            | SourceConfig::Geoparquet { .. }
            | SourceConfig::Shapefile { .. }
            | SourceConfig::Filegdb { .. }
            | SourceConfig::Flatgeobuf { .. }
            | SourceConfig::Esrijson { .. }
            | SourceConfig::Kml { .. }
            | SourceConfig::Osm { .. }
            | SourceConfig::Gpx { .. }
            | SourceConfig::Gml { .. }
            | SourceConfig::Sqlite { .. }
            | SourceConfig::Mapinfo { .. }
            | SourceConfig::Dxf { .. }
            | SourceConfig::Csv { .. }
            | SourceConfig::Las { .. }
            | SourceConfig::Copc { .. }
            | SourceConfig::Netcdf { .. }
            | SourceConfig::Zarr { .. }
            | SourceConfig::Vrt { .. }
            | SourceConfig::Jp2 { .. }
            | SourceConfig::XyzTiles { .. }
            | SourceConfig::Wmts { .. }
            | SourceConfig::Wms { .. }
            | SourceConfig::Wcs { .. }
            | SourceConfig::MbtilesRaster { .. }
            | SourceConfig::Postgis { .. }
            | SourceConfig::PostgisRaster { .. }
            | SourceConfig::Grib { .. }
            | SourceConfig::Aaigrid(_)
            | SourceConfig::Xyz(_)
            | SourceConfig::Envi(_)
            | SourceConfig::Hfa(_)
            | SourceConfig::Srtmhgt(_)
            | SourceConfig::Ehdr(_)
            | SourceConfig::Mvt(_)
            | SourceConfig::Mbtiles(_)
            | SourceConfig::Pmtiles(_) => None,
            SourceConfig::Stac {
                api,
                collection,
                assets,
                bbox,
                datetime,
                composite,
                value_kind,
                item_mask,
                poll_seconds,
                sas_token,
                needs_one_sun_position,
            } => {
                let mut search = StacSearch::new(api, collection, &assets[0], *bbox);
                search.assets = assets.clone();
                search.datetime = datetime.clone();
                search.composite = composite.map(Composite::from).unwrap_or_default();
                search.polled = poll_seconds.is_some();
                search.needs_one_sun_position = *needs_one_sun_position;
                search.sas_token = sas_token.clone().map(SasTokenService::from);
                search.item_mask = item_mask.as_ref().map(|mask| ItemMask {
                    asset: mask.asset.clone(),
                    valid_values: mask.valid_values.clone(),
                });
                search.value_kinds = match value_kind {
                    AssetValueKindsConfig::EveryAsset(kind) => assets
                        .iter()
                        .map(|asset| (asset.clone(), ValueKind::from(*kind)))
                        .collect(),
                    AssetValueKindsConfig::PerAsset(kinds) => kinds
                        .iter()
                        .map(|(asset, kind)| (asset.clone(), ValueKind::from(*kind)))
                        .collect(),
                };
                Some(search)
            }
        }
    }
}
