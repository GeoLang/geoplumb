pub mod algebra;
mod antimeridian;
pub mod band_math;
mod band_trend;
mod basin_report;
mod best_areas;
mod blocked_crossings;
mod carve_lines;
pub mod cast;
mod cf_calendar;
mod cf_grid;
mod class_band;
pub mod clip_raster;
pub mod cog;
pub mod color_relief;
pub mod copc;
mod corrected_dem;
mod csv_reader;
#[cfg(feature = "cuda")]
pub mod cuda;
mod curve_number;
#[cfg(any(feature = "wgpu", feature = "cuda"))]
mod device_transfer;
mod dimap;
mod dxf;
mod esrijson;
pub mod fgb;
pub mod filegdb;
pub mod fill_nodata;
mod geojson;
#[cfg(feature = "geoparquet")]
pub mod geoparquet;
pub mod gml;
mod gml_geometry;
pub mod gpkg;
pub mod gpx;
mod grib;
pub mod groundwater;
pub mod height_above_drainage;
mod heights_from_contours;
mod horizon_report;
pub mod hydrology;
pub mod jp2;
mod jp2_writer;
mod json_c;
pub mod kml;
pub mod least_cost;
pub mod live;
mod mapinfo;
mod mbtiles;
pub mod mean_shift;
pub mod mosaic;
mod mvt_tile;
pub mod netcdf;
mod netcdf_writer;
mod ogr_text;
#[cfg(feature = "onnx")]
pub mod onnx;
pub mod osm;
pub mod pam;
mod pansharpen;
mod patches;
mod placed_image;
pub mod plant_water_use;
pub mod points;
pub mod postgis;
pub mod postgis_raster;
mod postgis_writer;
mod proj_grids;
pub mod proximity;
mod raise_walls;
mod range_doppler;
mod raster_file;
pub mod raster_vector;
pub mod raw_scene;
mod reflectance;
pub mod remote;
pub mod reproject;
pub mod rpc;
pub mod runoff;
pub mod scene_image;
pub mod sensor_heights;
pub mod sensor_ortho;
pub mod sentinel1;
pub(crate) mod sentinel1_files;
pub mod sentinel2;
mod shapefile_reader;
mod shapefile_writer;
pub mod sieve;
pub mod solar;
mod solar_period;
pub mod source;
pub mod spline;
mod sqlite;
mod square_grid;
pub mod stac;
mod stacked_bands;
pub(crate) mod stored_grid;
mod streams;
mod suitability;
mod sun_incidence;
pub mod tasseled_cap;
pub mod tensor;
pub mod terrain;
pub mod texture;
mod til;
pub mod tile_service;
mod tileset_writer;
pub mod time_stack;
pub mod translate;
mod value_of_class;
pub mod vec_ops;
pub mod vector;
pub mod vector_tile;
pub mod viewshed;
pub mod vrt;
mod water_hollows;
pub mod wcs;
#[cfg(feature = "wgpu")]
pub mod wgpu;
mod where_clause;
mod wildfire;
pub mod wms;
pub mod wmts;
pub mod zarr;
mod zarr_writer;

#[cfg(feature = "cuda")]
pub use self::cuda::{CudaDownload, CudaUpload};
pub use self::jp2::{Jp2Dataset, Jp2Level, Jp2Src};
pub use self::jp2_writer::write_jp2;
#[cfg(feature = "onnx")]
pub use self::onnx::{BoxOutputs, ModelHead, OnnxModel, OnnxModelConfig, Provider};
#[cfg(feature = "wgpu")]
pub use self::wgpu::{Download, Upload, WgpuConvolve};
pub use algebra::{Combine, MapAlgebra};
pub use band_math::BandMath;
pub use band_trend::{BandTrend, SIGNIFICANT_CHANCE, TREND_BAND_NAMES, TREND_BANDS, trend_bands};
pub use basin_report::{BasinReport, BasinReportSettings, DesignStorm};
pub use best_areas::{BestAreas, BestAreasGoal};
pub use blocked_crossings::{
    BlockedCrossings, BlockedCrossingsSettings, IndexedLines, NumberedLine,
};
pub use carve_lines::{CarveLines, WideLine};
pub use cast::Cast;
pub use class_band::ClassBand;
pub use clip_raster::ClipRaster;
pub use cog::CogSrc;
pub use color_relief::ColorRelief;
pub use copc::{CopcRemoteRange, CopcSrc};
pub use corrected_dem::CorrectedDem;
pub use csv_reader::read_csv;
pub use dxf::{DxfDrawing, read_dxf};
pub use esrijson::{
    ESRIJSON_URL_LAYER, is_esrijson, is_likely_esrijson_url, read_esrijson, read_esrijson_url,
};
pub use fgb::{FlatgeobufSrc, write_flatgeobuf};
pub use filegdb::{
    Cardinality, CodedValue, CoordinateResolution, DomainFieldType, DomainKind, FieldDomain,
    FileGdbTable, Geodatabase, MergePolicy, RangeBound, RangeDateTime, RelatedTableType,
    Relationship, RelationshipType, ShapeTransform, SplitPolicy, WrittenTable, filegdb_layers,
    read_filegdb_layer, write_filegdb_geopackage,
};
pub use fill_nodata::FillNodata;
pub use flood_depth::FloodDepth;
pub use geojson::{geojson_crs, write_geojson_layer, write_rfc7946_layer};
#[cfg(feature = "geoparquet")]
pub use geoparquet::{GeoparquetSrc, PropertyType, write_geoparquet};
pub(crate) use geoplumb_filegdb::{organize_polygons, xml};
pub use gml::{GmlFile, read_gml};
pub use gpkg::{GpkgSrc, feature_tables, read_geopackage, write_geopackage};
pub use gpx::{GPX_LAYERS, read_gpx_layer};
pub use groundwater::{
    FixedLevelsAre, GroundwaterBand, GroundwaterCover, GroundwaterLevel, GroundwaterModel,
    GroundwaterPollution, PollutedGroundwater, PollutionModel, PollutionSource, PumpedWell,
};
pub use height_above_drainage::HeightAboveDrainage;
pub use heights_from_contours::{HeightsFromContours, contour_margin_cells};
pub use horizon_report::{HORIZON_DIRECTIONS, HorizonReport, HorizonReportSettings};
pub use hydrology::{
    DepressionRouting, FlowAccumulation, FlowDirection, FlowPartition, StreamOrder, Watershed,
};
pub use kml::{KmlLayer, read_kml, write_kml};
pub use least_cost::{CumulativeCost, LeastCostPath, LeastCostSearch, TravelCost};
pub use live::{LiveSource, OpenedSource};
pub use mapinfo::read_mapinfo;
pub use mbtiles::{MbtilesImages, mbtiles_format};
pub use mean_shift::MeanShift;
pub use mosaic::Mosaic;
pub use netcdf::{NetcdfFile, NetcdfLayer, NetcdfSrc};
pub use netcdf_writer::write_netcdf;
pub use osm::{OsmFile, OsmLayer, read_osm};
pub use pansharpen::Pansharpen;
pub use patches::{
    MOST_PATCH_POINTS, MOST_PATCHES, MeasuredPatches, PatchGrid, PatchSettings, Patches,
};
pub use placed_image::{PlacedImage, ranges_of_blocks};
pub use points::{GridAlgorithm, IdwGrid, LasSrc, PointGrid, SearchEllipse};
pub use postgis::{FeatureQuery, GeometryTable, PostgisLayer, PostgisSrc, geometry_tables};
pub use postgis_raster::PostgisRasterSrc;
pub use postgis_writer::write_postgis_table;
pub use proximity::{DistanceUnits, Proximity, ProximityOptions};
pub use raise_walls::RaiseWalls;
pub use raster_file::{RasterFile, RasterFileFormat, RasterFileSrc};
pub use raster_vector::{Contours, MOST_OUTLINE_POINTS, Polygonize, points_of_outlines};
pub use remote::{RemoteRange, SasTokenService};
pub use reproject::{GridResampling, Reproject, project_geometry, projected_envelope};
pub use runoff::Runoff;
pub use sentinel2::{Sentinel2Band, Sentinel2Product, Sentinel2Src, is_sentinel2_product};
pub use shapefile_reader::read_shapefile;
pub use shapefile_writer::{RenamedField, write_shapefile};
pub use sieve::Sieve;
pub use solar::{SolarEnergy, SolarOutput};
pub use solar_period::SolarEnergyOfPeriod;
pub use source::RasterSrc;
pub use spline::Spline;
pub use sqlite::{SqliteDatabase, is_sqlite};
pub use square_grid::{SquareGridSrc, StoredRaster};
pub use stac::{Composite, ItemMask, StacSearch, StacSrc};
pub use stacked_bands::StackedBands;
pub use streams::{
    MOST_STREAM_BASIN_CORNERS, MOST_STREAM_POINTS, PathEnd, RaindropEnd, RaindropPath,
    RaindropSettings, StreamBasins, StreamLines, StreamSettings,
};
pub use suitability::Suitability;
pub use sun_incidence::{SunIncidence, SunIncidenceBand};
pub use tensor::{ClassRule, TensorConv, ToClasses, ToRaster, ToTensor};
pub use terrano_core::Connectedness;
pub use texture::Texture;
pub use tile_service::TileServiceSrc;
pub use tileset_writer::{TilesetContent, TilesetDescription, write_mbtiles, write_pmtiles};
pub use time_stack::TimeStack;
pub use translate::{LinearScale, OutputNodata, Translate, TranslateOptions};
pub use value_of_class::ValueOfClass;
pub use vec_ops::{ArithmeticOperator, Expression, VecClip, VecExpression, VecFilter, VecSchema};
pub use vector::{Burn, OgrLayer, Rasterize, VecSrc};
pub use vector_tile::{VectorTileFormat, VectorTileLayer, VectorTileSrc, vector_tile_layers};
pub use viewshed::{Observer, Viewshed};
pub use vrt::{PixelRect, VrtBand, VrtDataset, VrtSource, VrtSrc, nodata_number};
pub use water_hollows::{HollowDepth, HollowSearch, WaterHollows};
pub use wcs::{WcsCoverage, WcsSrc};
pub use where_clause::WhereClause;
pub use wildfire::{
    CheckedFuelClasses, FireArrivalTime, FirePath, FireSearch, FireSpreadRate, FuelClasses,
    is_at_the_edge,
};
pub use wms::WmsSrc;
pub use wmts::WmtsLayer;
pub use zarr::{ZarrLayer, ZarrSrc, ZarrStore};
pub use zarr_writer::write_zarr;

pub(crate) fn default_adapters() -> Vec<crate::element::Adapter> {
    vec![Reproject::adapter(), Cast::adapter(), ToTensor::adapter()]
}
pub use terrain::{
    Aspect, ElevationCells, GroundMetres, Hillshade, RuggednessAlgorithm, Slope, SlopeUnit,
    TerrainIndex, TerrainIndexBand, gdaldem_aspect, gdaldem_hillshade,
};
pub mod mask;
pub use mask::QualityMask;
pub mod flood_depth;
pub mod focal;
pub use focal::{Focal, FocalOp};
pub mod decibels;
pub use decibels::Decibels;
pub mod despeckle;
pub use despeckle::Despeckle;
pub mod curvature;
pub use curvature::{Curvature, CurvatureBand};
pub use curve_number::{ClassValues, CurveNumberRunoff};
mod forest_fragmentation;
pub mod geomorphon;
pub use forest_fragmentation::ForestFragmentation;
pub use geomorphon::Geomorphon;
pub mod ls_factor;
pub use ls_factor::LsFactor;
pub mod landslide_rain;
pub use landslide_rain::LandslideRain;
pub mod wetness_index;
pub use wetness_index::WetnessIndex;
pub mod smooth_terrain;
pub use smooth_terrain::{SmoothTerrain, SmoothingStrength};
pub mod terrain_position;
pub use terrain_position::{TerrainPosition, TerrainPositionBands};
pub mod valley_flatness;
pub use valley_flatness::ValleyFlatness;

/// length and modification time of a file a source reads by path, so a
/// rewritten file gets a new identity
pub fn file_stamp(path: &std::path::Path) -> String {
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(e) => return format!("file_error={:?}", e.to_string()),
    };
    let modified = metadata
        .modified()
        .map_err(|e| e.to_string())
        .and_then(|t| {
            t.duration_since(std::time::UNIX_EPOCH)
                .map_err(|e| e.to_string())
        });
    match modified {
        Ok(since_epoch) => format!(
            "file_bytes={} file_modified_ns={}",
            metadata.len(),
            since_epoch.as_nanos()
        ),
        Err(e) => format!("file_bytes={} file_modified_error={e:?}", metadata.len()),
    }
}
