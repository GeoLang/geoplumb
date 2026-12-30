use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use geoplumb::caps::{CapsPattern, CapsSet, Constraint, FieldMask, RasterPattern, ValueKind};
use geoplumb::elements::{
    Aspect, CogSrc, Combine, Contours, CumulativeCost, Curvature, CurvatureBand, FloodDepth,
    FlowAccumulation, FlowDirection, Focal, FocalOp, Geomorphon, GridResampling,
    HeightAboveDrainage, Hillshade, HollowDepth, HollowSearch, HorizonReport,
    HorizonReportSettings, LandslideRain, LeastCostSearch, LsFactor, MeanShift, Mosaic, Observer,
    Polygonize, Reproject, RuggednessAlgorithm, Runoff, Slope, SmoothTerrain, SmoothingStrength,
    SolarEnergy, SolarEnergyOfPeriod, SolarOutput, StreamOrder, SunIncidence, TerrainIndex,
    TerrainIndexBand, TerrainPosition, TerrainPositionBands, Texture, TravelCost, ValleyFlatness,
    Viewshed, Watershed, WetnessIndex,
};
use geoplumb::resample::{Footprint, Kernel, Resampling};
use geoplumb::window::GridSpec;
use geoplumb::zonal::{PixelStatistics, window_statistics, zonal_statistics};
use geoplumb::{
    Bbox, Chunk, Crs, Engine, Graph, NodeId, Source, Transform, VectorFeature, WindowReq,
};
use terrano_core::{
    BinaryOp, ClearSky, CogParams, HillsideSoil, Raster, SampleFormat, Storm, SunPosition,
    write_cog,
};
use topoi_core::geojson::FeatureGeometry;
use topoi_core::{Coord, Polygon};

const SIDE: usize = 40;
const CELL: f64 = 10.0;
const WEST: f64 = 500_000.0;
const NORTH: f64 = 5_100_000.0;

fn utm_32n() -> Crs {
    Crs::from_epsg(32632).unwrap()
}

// a byte tiff without a nodata value has no way to mark the cells outside it, and a float one has nan
const FORMATS: [SampleFormat; 2] = [SampleFormat::U8, SampleFormat::F32];

fn source(
    format: SampleFormat,
    first_column: usize,
    columns: usize,
    value: fn(usize, usize) -> u8,
    value_kind: ValueKind,
) -> CogSrc<&'static [u8]> {
    let values = (0..columns * SIDE)
        .map(|index| f64::from(value(first_column + index % columns, index / columns)))
        .collect();
    let raster = Raster::from_vec(columns, SIDE, values, CELL, f64::NAN).unwrap();
    let params = CogParams {
        geo_keys: utm_32n().geo_keys().unwrap().unwrap(),
        origin_x: WEST + first_column as f64 * CELL,
        origin_y: NORTH,
        pixel_width: CELL,
        pixel_height: CELL,
        format,
        nodata: None,
        ..CogParams::default()
    };
    let mut file = Vec::new();
    write_cog(&raster, &params, &mut file).unwrap();
    CogSrc::open(&*file.leak(), value_kind, None).unwrap()
}

fn pattern(column: usize, row: usize) -> u8 {
    (100 + (column * 7 + row * 13) % 31) as u8
}

fn extent() -> Bbox {
    let side = SIDE as f64 * CELL;
    Bbox::new(WEST, NORTH - side, WEST + side, NORTH)
}

async fn values(engine: &Engine, node: NodeId, bbox: Bbox) -> Vec<f64> {
    let request = WindowReq {
        bbox,
        resolution: CELL,
        time: None,
    };
    let chunk = engine.pull(node, request).await.unwrap();
    let band = chunk
        .raster()
        .unwrap()
        .bands
        .band(0)
        .unwrap()
        .to_raster()
        .unwrap()
        .into_owned();
    band.data()
        .iter()
        .map(|&value| {
            if band.is_nodata(value) {
                f64::NAN
            } else {
                value
            }
        })
        .collect()
}

async fn transformed(format: SampleFormat, element: Box<dyn Transform>) -> Vec<f64> {
    let mut graph = Graph::new();
    let input = graph.add_source(Box::new(source(
        format,
        0,
        SIDE,
        pattern,
        ValueKind::Continuous,
    )));
    let node = graph.add_transform(input, element);
    let engine = Engine::new(graph, 64 << 20).unwrap();
    values(&engine, node, extent()).await
}

fn position_bands(position: TerrainPosition) -> TerrainPositionBands {
    TerrainPositionBands::new(position).unwrap()
}

fn assert_same(byte: &[f64], float: &[f64], tolerance: f64, name: &str) {
    assert_eq!(byte.len(), float.len());
    for (index, (byte, float)) in byte.iter().zip(float).enumerate() {
        assert!(
            (byte.is_nan() && float.is_nan()) || (byte - float).abs() <= tolerance,
            "{name} at column {} row {}: byte {byte}, float {float}",
            index % SIDE,
            index / SIDE
        );
    }
}

#[tokio::test]
async fn neighbourhood_ops_leave_out_the_cells_past_a_byte_raster() {
    let index_band = |index| Box::new(TerrainIndexBand::new(index)) as Box<dyn Transform>;
    type Build = fn() -> Box<dyn Transform>;
    let ops: [(&str, Build); 13] = [
        ("focal", || Box::new(Focal::new(FocalOp::Mean, 2))),
        ("slope", || Box::new(Slope::default())),
        ("aspect", || Box::new(Aspect::default())),
        ("hillshade", || Box::new(Hillshade::new(315.0, 45.0))),
        ("curvature", || {
            Box::new(CurvatureBand::new(Curvature::Tangential))
        }),
        ("curvature within a distance", || {
            Box::new(CurvatureBand::new(Curvature::Tangential).within_distance(30.0))
        }),
        ("geomorphon", || {
            Box::new(Geomorphon::new(45.0, 1.0).unwrap())
        }),
        ("smooth_terrain", || {
            Box::new(SmoothTerrain::new(SmoothingStrength::Strong, 5.0).unwrap())
        }),
        ("slope_position", || {
            Box::new(position_bands(TerrainPosition::SlopePosition {
                distance_metres: 45.0,
                flatness_degrees: 5.0,
            }))
        }),
        ("largest_deviation", || {
            Box::new(position_bands(TerrainPosition::LargestDeviation {
                smallest_distance_metres: 10.0,
                largest_distance_metres: 60.0,
            }))
        }),
        ("height_percentile", || {
            Box::new(position_bands(TerrainPosition::HeightPercentile {
                distance_metres: 30.0,
            }))
        }),
        ("mean_shift", || Box::new(MeanShift::new(2, 10.0).unwrap())),
        ("texture", || {
            Box::new(Texture::new(90.0, 140.0, 8, 2, [1, 1]).unwrap())
        }),
    ];
    for (name, build) in ops {
        let [byte, float] = FORMATS.map(|format| transformed(format, build()));
        assert_same(&byte.await, &float.await, 0.0, name);
    }
    for index in [
        TerrainIndex::Roughness,
        TerrainIndex::TopographicPosition,
        TerrainIndex::Ruggedness(RuggednessAlgorithm::Riley),
    ] {
        let [byte, float] = FORMATS.map(|format| transformed(format, index_band(index)));
        assert_same(&byte.await, &float.await, 0.0, &format!("{index:?}"));
    }
}

#[tokio::test]
async fn resampling_leaves_out_the_cells_past_a_byte_raster() {
    for method in [
        Resampling::Kernel(Kernel::Bilinear),
        Resampling::Kernel(Kernel::Cubic),
        Resampling::Kernel(Kernel::Lanczos),
        Resampling::Footprint(Footprint::Average),
        Resampling::Footprint(Footprint::Min),
    ] {
        // a grid shifted by 0.3 of a pixel, so every kernel at the edge reaches past the raster
        let onto_shifted_grid = || {
            Box::new(Reproject::onto_grid(
                utm_32n(),
                WEST + 0.3 * CELL,
                NORTH - 0.3 * CELL,
                CELL,
                Some(GridResampling {
                    method,
                    scale_extent: extent(),
                }),
            ))
        };
        let [byte, float] = FORMATS.map(|format| transformed(format, onto_shifted_grid()));
        // a byte output without a nodata value is 0 where the float one is nan
        let float: Vec<f64> = float
            .await
            .into_iter()
            .map(|value| if value.is_nan() { 0.0 } else { value })
            .collect();
        assert_same(&byte.await, &float, 0.5, &format!("{method:?}"));
    }
}

fn two_inputs(format: SampleFormat, join: Box<dyn geoplumb::Fanin>) -> (Engine, NodeId) {
    let mut graph = Graph::new();
    let half = SIDE / 2;
    let inputs = [0, half].map(|first_column| {
        graph.add_source(Box::new(source(
            format,
            first_column,
            half,
            pattern,
            ValueKind::Continuous,
        )))
    });
    let node = graph.add_fanin(&inputs, join);
    (Engine::new(graph, 64 << 20).unwrap(), node)
}

#[tokio::test]
async fn a_mosaic_shows_the_second_byte_raster_beside_the_first() {
    let expected: Vec<f64> = (0..SIDE * SIDE)
        .map(|index| f64::from(pattern(index % SIDE, index / SIDE)))
        .collect();
    for format in FORMATS {
        let (engine, node) = two_inputs(format, Box::new(Mosaic::default()));
        assert_eq!(
            values(&engine, node, extent()).await,
            expected,
            "{format:?}"
        );
    }
}

#[tokio::test]
async fn combine_is_nodata_where_one_byte_raster_ends() {
    for format in FORMATS {
        let (engine, node) = two_inputs(format, Box::new(Combine::new(BinaryOp::Add)));
        let sums = values(&engine, node, extent()).await;
        assert!(sums.iter().all(|value| value.is_nan()), "{format:?}");
    }
}

#[tokio::test]
async fn the_sun_incidence_leaves_out_the_cells_past_a_byte_dem() {
    let sun = SunPosition {
        zenith_degrees: 45.0,
        azimuth_degrees: 180.0,
    };
    let [byte, float] = FORMATS.map(|format| transformed(format, Box::new(SunIncidence::new(sun))));
    let (byte, float) = (byte.await, float.await);
    assert_same(&byte, &float, 0.0, "sun_incidence");
    for (index, cosine) in byte.iter().enumerate() {
        let (column, row) = (index % SIDE, index / SIDE);
        let has_neighbours = (1..SIDE - 1).contains(&column) && (1..SIDE - 1).contains(&row);
        assert_eq!(cosine.is_finite(), has_neighbours, "{column} {row}");
    }
}

#[tokio::test]
async fn contours_and_polygons_stay_inside_a_byte_raster() {
    let constant = |_, _| 100;
    let around = extent().expand(5.0 * CELL);
    let elements: [(ValueKind, Box<dyn Transform>, usize); 2] = [
        (ValueKind::Continuous, Box::new(Contours::new(30.0, 0.0)), 0),
        (ValueKind::Categorical, Box::new(Polygonize::default()), 1),
    ];
    for (value_kind, element, features) in elements {
        let mut graph = Graph::new();
        let input = graph.add_source(Box::new(source(
            SampleFormat::U8,
            0,
            SIDE,
            constant,
            value_kind,
        )));
        let node = graph.add_transform(input, element);
        let engine = Engine::new(graph, 64 << 20).unwrap();
        let request = WindowReq {
            bbox: around,
            resolution: CELL,
            time: None,
        };
        let chunk = engine.pull(node, request).await.unwrap();
        let found = &chunk.vector().unwrap().features;
        let classes: Vec<_> = found.iter().map(|feature| &feature.properties).collect();
        assert_eq!(found.len(), features, "{classes:?}");
    }
}

#[tokio::test]
async fn window_statistics_count_only_the_cells_of_a_byte_raster() {
    let mut graph = Graph::new();
    let node = graph.add_source(Box::new(source(
        SampleFormat::U8,
        0,
        SIDE,
        pattern,
        ValueKind::Continuous,
    )));
    let engine = Engine::new(graph, 64 << 20).unwrap();
    let window = WindowReq {
        bbox: extent().expand(300.0 * CELL),
        resolution: CELL,
        time: None,
    };
    let statistics = window_statistics(&engine, node, window).await.unwrap();
    assert_eq!(statistics.count, SIDE * SIDE);
    let expected: f64 = (0..SIDE * SIDE)
        .map(|index| f64::from(pattern(index % SIDE, index / SIDE)))
        .sum();
    assert_eq!(statistics.sum, expected);
}

#[tokio::test]
async fn region_ops_leave_out_the_cells_past_a_byte_raster() {
    let around = extent().expand(10.0 * CELL);
    let center = Observer {
        x: WEST + 20.5 * CELL,
        y: NORTH - 20.5 * CELL,
        height: 2.0,
    };
    type Build = fn(Bbox, Observer) -> Box<dyn Transform>;
    let elements: [(&str, Build); 16] = [
        ("flow_direction", |region, _| {
            Box::new(FlowDirection::new(utm_32n(), region))
        }),
        ("flow_accumulation", |region, _| {
            Box::new(FlowAccumulation::new(utm_32n(), region))
        }),
        ("watershed", |region, _| {
            Box::new(Watershed::new(utm_32n(), region))
        }),
        ("stream_order", |region, _| {
            Box::new(StreamOrder::new(utm_32n(), region, 4.0 * CELL * CELL))
        }),
        ("height_above_drainage", |region, _| {
            let threshold = 4.0 * CELL * CELL;
            Box::new(HeightAboveDrainage::new(utm_32n(), region, threshold))
        }),
        ("flood_depth", |region, center| {
            let start = Coord::new(center.x, center.y);
            Box::new(FloodDepth::new(129.0, vec![start], Some(region)))
        }),
        ("hollow_depth", |region, _| {
            Box::new(HollowDepth::new(HollowSearch {
                crs: utm_32n(),
                region,
                smallest_cubic_metres: 0.0,
            }))
        }),
        ("cumulative_cost", |region, observer| {
            Box::new(CumulativeCost::new(LeastCostSearch {
                crs: utm_32n(),
                region,
                starts: vec![Coord::new(observer.x, observer.y)],
                travel_cost: TravelCost::PerCrsUnit,
            }))
        }),
        ("runoff", |region, _| {
            let storm = Storm {
                rainfall_metres_per_second: 1e-5,
                infiltration_metres_per_second: 0.0,
                duration_seconds: 300.0,
                manning_roughness: 0.05,
            };
            Box::new(Runoff::new(utm_32n(), region, storm))
        }),
        ("viewshed", |_, observer| {
            Box::new(Viewshed::new(observer, 30.0 * CELL))
        }),
        ("ls_factor", |region, _| {
            Box::new(LsFactor::new(utm_32n(), region, 304.8))
        }),
        ("wetness_index", |region, _| {
            Box::new(WetnessIndex::new(utm_32n(), region))
        }),
        ("landslide_rain", |region, _| {
            let soil = HillsideSoil {
                depth_metres: 1.0,
                kilograms_per_cubic_metre: 1600.0,
                friction_angle_degrees: 45.0,
                cohesion_pascals: 0.0,
                conductivity_metres_per_day: 65.0,
            };
            Box::new(LandslideRain::new(utm_32n(), region, soil))
        }),
        ("solar_energy_of_period", |region, _| {
            let sky = ClearSky {
                linke_turbidity: 3.0,
                albedo: 0.2,
            };
            let dates = "2026-06-20".into()..="2026-06-21".into();
            Box::new(SolarEnergyOfPeriod::new(utm_32n(), region, dates, sky))
        }),
        ("valley_flatness", |region, _| {
            Box::new(ValleyFlatness::new(utm_32n(), region))
        }),
        ("solar_energy", |region, _| {
            let sky = ClearSky {
                linke_turbidity: 3.0,
                albedo: 0.2,
            };
            let output = SolarOutput::Energy;
            Box::new(SolarEnergy::new(
                utm_32n(),
                region,
                "2026-06-21".into(),
                sky,
                output,
            ))
        }),
    ];
    for (name, build) in elements {
        let [byte, float] = FORMATS.map(|format| async move {
            let mut graph = Graph::new();
            let input = graph.add_source(Box::new(source(
                format,
                0,
                SIDE,
                pattern,
                ValueKind::Continuous,
            )));
            let node = graph.add_transform(input, build(around, center));
            let engine = Engine::new(graph, 64 << 20).unwrap();
            values(&engine, node, around).await
        });
        let (byte, float) = (byte.await, float.await);
        assert!(byte.iter().any(|value| value.is_finite()), "{name}");
        for (index, (byte, float)) in byte.iter().zip(&float).enumerate() {
            assert!(
                byte == float || (byte.is_nan() && float.is_nan()),
                "{name} at cell {index}: byte {byte}, float {float}"
            );
        }
    }
}

#[tokio::test]
async fn a_horizon_ends_with_the_cells_of_a_byte_raster() {
    let around = extent().expand(10.0 * CELL);
    let [byte, float] = FORMATS.map(|format| async move {
        let mut graph = Graph::new();
        let kind = ValueKind::Continuous;
        let input = graph.add_source(Box::new(source(format, 0, SIDE, pattern, kind)));
        let report = HorizonReport::new(HorizonReportSettings {
            crs: utm_32n(),
            region: around,
            point: Coord::new(WEST + 20.5 * CELL, NORTH - 20.5 * CELL),
            date: "2026-06-21".into(),
        });
        let node = graph.add_transform(input, Box::new(report));
        let engine = Engine::new(graph, 64 << 20).unwrap();
        let request = WindowReq {
            bbox: around,
            resolution: CELL,
            time: None,
        };
        let chunk = engine.pull(node, request).await.unwrap();
        chunk.vector().unwrap().features[0].properties.clone()
    });
    let (byte, float) = (byte.await, float.await);
    // 19 cells from the middle of cell 20 to that of cell 39
    let end = byte["heights_end_metres"].as_f64().unwrap();
    assert!((end - 190.0).abs() < 1.0, "{end}");
    assert_eq!(byte, float);
}

const TILTED_COLUMNS: usize = 200;

// 250 km east of the central meridian of utm zone 32, whose rows there run 2.3 degrees off those of web mercator
fn tilted_source(format: SampleFormat) -> CogSrc<&'static [u8]> {
    source(
        format,
        25_000,
        TILTED_COLUMNS,
        |_, _| 100,
        ValueKind::Continuous,
    )
}

fn tilted_bounding_box() -> Bbox {
    let (engine, node) = in_web_mercator(SampleFormat::U8, None);
    engine.extent(node).unwrap()
}

fn in_web_mercator(format: SampleFormat, resampling: Option<Resampling>) -> (Engine, NodeId) {
    let mut graph = Graph::new();
    let input = graph.add_source(Box::new(tilted_source(format)));
    let reproject = match resampling {
        None => Reproject::new(Crs::web_mercator()),
        Some(method) => Reproject::onto_grid(
            Crs::web_mercator(),
            0.0,
            0.0,
            CELL,
            Some(GridResampling {
                method,
                scale_extent: tilted_bounding_box(),
            }),
        ),
    };
    let node = graph.add_transform(input, Box::new(reproject));
    (Engine::new(graph, 64 << 20).unwrap(), node)
}

#[tokio::test]
async fn statistics_of_a_reprojected_byte_raster_leave_out_the_corners_of_its_bounding_box() {
    for resampling in [
        None,
        Some(Resampling::Nearest),
        Some(Resampling::Kernel(Kernel::Cubic)),
        Some(Resampling::Footprint(Footprint::Average)),
    ] {
        let [byte, float] = FORMATS.map(|format| async move {
            let (engine, node) = in_web_mercator(format, resampling);
            let bbox = engine.extent(node).unwrap();
            let window = WindowReq {
                bbox,
                resolution: engine.grid(node).base_resolution,
                time: None,
            };
            let zone = VectorFeature {
                id: 7,
                geometry: FeatureGeometry::Polygon(Polygon::from_coords(&[
                    Coord::new(bbox.min_x, bbox.min_y),
                    Coord::new(bbox.max_x, bbox.min_y),
                    Coord::new(bbox.max_x, bbox.max_y),
                    Coord::new(bbox.min_x, bbox.max_y),
                    Coord::new(bbox.min_x, bbox.min_y),
                ])),
                properties: Default::default(),
            };
            let zones = zonal_statistics(&engine, node, &[zone], window)
                .await
                .unwrap();
            let [zone] = zones[..] else {
                panic!("{} zones", zones.len());
            };
            let whole = window_statistics(&engine, node, window).await.unwrap();
            let pixels = bbox.width() * bbox.height() / window.resolution.powi(2);
            (whole, zone.statistics, pixels)
        });
        let (byte, byte_zone, pixels) = byte.await;
        let (float, float_zone, _) = float.await;
        let hundreds = |count: usize| PixelStatistics {
            count,
            sum: 100.0 * count as f64,
            minimum: 100.0,
            maximum: 100.0,
        };
        assert_eq!(byte, hundreds(float.count), "{resampling:?}");
        assert_eq!(byte_zone, hundreds(float_zone.count), "{resampling:?}");
        // the raster turned by 2.3 degrees covers 82 percent of its bounding box
        assert!(
            (byte.count as f64) < 0.95 * pixels,
            "{resampling:?}: {} of {pixels} pixels",
            byte.count
        );
    }
}

#[tokio::test]
async fn flow_over_a_reprojected_byte_raster_stays_inside_it() {
    let region = tilted_bounding_box();
    let [byte, float] = FORMATS.map(|format| async move {
        let mut graph = Graph::new();
        let input = graph.add_source(Box::new(tilted_source(format)));
        let flow = FlowDirection::new(Crs::web_mercator(), region);
        let node = graph.add_transform(input, Box::new(flow));
        let engine = Engine::new(graph, 64 << 20).unwrap();
        values(&engine, node, region).await
    });
    let absent = |values: Vec<f64>| values.iter().map(|v| v.is_nan()).collect::<Vec<bool>>();
    let (byte, float) = (absent(byte.await), absent(float.await));
    assert!(float.contains(&true) && float.contains(&false));
    assert_eq!(byte, float);
}

struct ReadsPastItsExtent {
    floats: CogSrc<&'static [u8]>,
    extent: Bbox,
}

impl Source for ReadsPastItsExtent {
    fn constraint(&self) -> Constraint {
        self.floats.constraint()
    }

    fn identity(&self) -> String {
        "ReadsPastItsExtent".into()
    }

    fn grid(&self) -> GridSpec {
        self.floats.grid()
    }

    fn extent(&self) -> Option<Bbox> {
        Some(self.extent)
    }

    fn data_bounds(&self) -> Option<Bbox> {
        None
    }

    fn read<'a>(
        &'a self,
        request: &'a WindowReq,
    ) -> futures::future::BoxFuture<'a, geoplumb::Result<Chunk>> {
        self.floats.read(request)
    }
}

#[tokio::test]
async fn ops_keep_the_data_a_source_has_past_its_extent() {
    let floats = || source(SampleFormat::F32, 0, SIDE, pattern, ValueKind::Continuous);
    let quarter = Bbox::new(WEST, NORTH - 10.0 * CELL, WEST + 10.0 * CELL, NORTH);
    type Build = fn(&mut Graph, NodeId) -> NodeId;
    let graphs: [(&str, Build); 5] = [
        ("focal", |graph, input| {
            graph.add_transform(input, Box::new(Focal::new(FocalOp::Mean, 2)))
        }),
        ("hillshade", |graph, input| {
            graph.add_transform(input, Box::new(Hillshade::new(315.0, 45.0)))
        }),
        ("reproject", |graph, input| {
            let shifted = Reproject::onto_grid(utm_32n(), WEST + 3.0, NORTH - 3.0, CELL, None);
            graph.add_transform(input, Box::new(shifted))
        }),
        ("slope of a reproject", |graph, input| {
            let shifted = Reproject::onto_grid(utm_32n(), WEST + 3.0, NORTH - 3.0, CELL, None);
            let reprojected = graph.add_transform(input, Box::new(shifted));
            graph.add_transform(reprojected, Box::new(Slope::default()))
        }),
        ("combine", |graph, input| {
            graph.add_fanin(&[input, input], Box::new(Combine::new(BinaryOp::Add)))
        }),
    ];
    for (name, build) in graphs {
        let pulled = async |source: Box<dyn Source>| {
            let mut graph = Graph::new();
            let input = graph.add_source(source);
            let node = build(&mut graph, input);
            let engine = Engine::new(graph, 64 << 20).unwrap();
            values(&engine, node, extent()).await
        };
        let past_extent = pulled(Box::new(ReadsPastItsExtent {
            floats: floats(),
            extent: quarter,
        }))
        .await;
        let whole = pulled(Box::new(floats())).await;
        assert_same(&past_extent, &whole, 0.0, name);
    }
}

struct CountsCells {
    cells: Arc<AtomicUsize>,
}

impl Transform for CountsCells {
    fn constraint(&self) -> Constraint {
        Constraint::Derived {
            input: CapsSet::any_raster(),
            passthrough: FieldMask::ALL,
            output: CapsPattern::Raster(RasterPattern::default()),
        }
    }

    fn identity(&self) -> String {
        "CountsCells".into()
    }

    fn plan(&self, out: &WindowReq) -> geoplumb::Result<WindowReq> {
        Ok(*out)
    }

    fn compute(&self, _out: &WindowReq, input: &Chunk) -> geoplumb::Result<Chunk> {
        let raster = input.raster()?;
        let cells = raster.width() * raster.height();
        self.cells.fetch_add(cells, Ordering::Relaxed);
        Ok(input.clone())
    }
}

struct Placement {
    crs: Crs,
    west: f64,
    north: f64,
    cell_size: f64,
}

const PLACED_SIDE: usize = 400;

fn placed_source(placement: &Placement) -> CogSrc<&'static [u8]> {
    let values = (0..PLACED_SIDE * PLACED_SIDE)
        .map(|index| (index % PLACED_SIDE + index / PLACED_SIDE) as f64)
        .collect();
    let raster = Raster::from_vec(
        PLACED_SIDE,
        PLACED_SIDE,
        values,
        placement.cell_size,
        f64::NAN,
    )
    .unwrap();
    let params = CogParams {
        geo_keys: placement.crs.geo_keys().unwrap().unwrap(),
        origin_x: placement.west,
        origin_y: placement.north,
        pixel_width: placement.cell_size,
        pixel_height: placement.cell_size,
        format: SampleFormat::F32,
        nodata: None,
        ..CogParams::default()
    };
    let mut file = Vec::new();
    write_cog(&raster, &params, &mut file).unwrap();
    CogSrc::open(&*file.leak(), ValueKind::Continuous, None).unwrap()
}

struct Pulled {
    values: Vec<f64>,
    cells_read: usize,
}

async fn reprojected(source: Box<dyn Source>, to: &Crs, window: WindowReq) -> Pulled {
    let cells = Arc::new(AtomicUsize::new(0));
    let mut graph = Graph::new();
    let input = graph.add_source(source);
    let counted = CountsCells {
        cells: Arc::clone(&cells),
    };
    let counted = graph.add_transform(input, Box::new(counted));
    let onto = Reproject::onto_grid(
        to.clone(),
        window.bbox.min_x,
        window.bbox.max_y,
        window.resolution,
        None,
    );
    let node = graph.add_transform(counted, Box::new(onto));
    let engine = Engine::new(graph, 64 << 20).unwrap();
    let chunk = engine.pull(node, window).await.unwrap();
    let band = chunk.raster().unwrap().bands.band(0).unwrap();
    Pulled {
        values: band.to_raster().unwrap().data().to_vec(),
        cells_read: cells.load(Ordering::Relaxed),
    }
}

#[tokio::test]
async fn a_window_across_180_degrees_reads_only_the_cells_of_the_raster() {
    let epsg = |code: u32| Crs::from_epsg(code).unwrap();
    let degrees = |west: f64| Placement {
        crs: Crs::wgs84(),
        west,
        north: -16.0,
        cell_size: 0.01,
    };
    let metres = |crs: Crs, west: f64| Placement {
        crs,
        west,
        north: 8_200_000.0,
        cell_size: 250.0,
    };
    // 180 degrees is at 820 km in zone 60 south and at 180 km in zone 1 south at these latitudes
    let square = |west: f64, north: f64, cell_size: f64| WindowReq {
        bbox: Bbox::new(
            west,
            north - 256.0 * cell_size,
            west + 256.0 * cell_size,
            north,
        ),
        resolution: cell_size,
        time: None,
    };
    let tile = |x: u32| {
        let tile = geoplumb::tile::XyzTile { z: 6, x, y: 34 };
        WindowReq {
            bbox: tile.bbox(),
            resolution: tile.resolution(),
            time: None,
        }
    };
    let cases = [
        (
            "west of 180 into zone 60",
            degrees(179.0),
            epsg(32760),
            square(780_000.0, 8_200_000.0, 1000.0),
        ),
        (
            "east of 180 into zone 1",
            degrees(-180.0),
            epsg(32701),
            square(150_000.0, 8_200_000.0, 1000.0),
        ),
        (
            "zone 60 into the last web mercator tile",
            metres(epsg(32760), 770_000.0),
            Crs::web_mercator(),
            tile(63),
        ),
        (
            "zone 1 into the first web mercator tile",
            metres(epsg(32701), 130_000.0),
            Crs::web_mercator(),
            tile(0),
        ),
        (
            "zone 60 into degrees",
            metres(epsg(32760), 770_000.0),
            Crs::wgs84(),
            square(179.0, -16.0, 0.01),
        ),
    ];
    for (name, placement, to, window) in cases {
        let bounded = placed_source(&placement);
        let unbounded = ReadsPastItsExtent {
            extent: bounded.extent(),
            floats: placed_source(&placement),
        };
        let bounded = reprojected(Box::new(bounded), &to, window).await;
        let unbounded = reprojected(Box::new(unbounded), &to, window).await;
        assert!(
            bounded.values.iter().any(|value| value.is_finite()),
            "{name}"
        );
        for (value, expected) in bounded.values.iter().zip(&unbounded.values) {
            assert!(
                value == expected || (value.is_nan() && expected.is_nan()),
                "{name}: {value}, {expected}"
            );
        }
        // the chunks of 256 cells that 404 columns and rows touch
        assert!(
            bounded.cells_read <= 3 * 2 * 256 * 256,
            "{name}: {} cells",
            bounded.cells_read
        );
    }
}

fn globe_source(value: f64) -> CogSrc<&'static [u8]> {
    const COLUMNS: usize = 360;
    const ROWS: usize = 180;
    let raster =
        Raster::from_vec(COLUMNS, ROWS, vec![value; COLUMNS * ROWS], 1.0, f64::NAN).unwrap();
    let params = CogParams {
        geo_keys: Crs::wgs84().geo_keys().unwrap().unwrap(),
        origin_x: -180.0,
        origin_y: 90.0,
        pixel_width: 1.0,
        pixel_height: 1.0,
        format: SampleFormat::F32,
        nodata: None,
        ..CogParams::default()
    };
    let mut file = Vec::new();
    write_cog(&raster, &params, &mut file).unwrap();
    CogSrc::open(&*file.leak(), ValueKind::Continuous, None).unwrap()
}

#[tokio::test]
async fn a_globe_covers_every_utm_zone() {
    // epsg's utm zones are 166021.44 to 833978.56 m east on the equator, and their corners are 9329005.18 m north at 84 degrees and 1116915.04 m at 80 south
    for zone in 1..=60 {
        for (code, south, north) in [
            (32600 + zone, 0.0, 9_329_005.18),
            (32700 + zone, 1_116_915.04, 10_000_000.0),
        ] {
            let mut graph = Graph::new();
            let globe = graph.add_source(Box::new(globe_source(500.0)));
            let crs = Crs::from_epsg(code).unwrap();
            let utm = Reproject::onto_grid(crs, 500_000.0, 5_000_000.0, 1000.0, None);
            let utm = graph.add_transform(globe, Box::new(utm));
            let engine = Engine::new(graph, 64 << 20).unwrap();
            let bounds = engine.data_bounds(utm).unwrap();
            assert!(
                bounds.min_x <= 166_021.44
                    && bounds.max_x >= 833_978.56
                    && bounds.min_y <= south
                    && bounds.max_y >= north,
                "{code}: {bounds:?}"
            );
        }
    }
}

#[tokio::test]
async fn slope_of_a_level_globe_is_zero_on_both_sides_of_a_utm_zone() {
    let mut graph = Graph::new();
    let globe = graph.add_source(Box::new(globe_source(500.0)));
    let onto = Reproject::onto_grid(utm_32n(), 372_000.0, 5_328_000.0, 1000.0, None);
    let utm = graph.add_transform(globe, Box::new(onto));
    let slope = graph.add_transform(utm, Box::new(Slope::default()));
    let engine = Engine::new(graph, 64 << 20).unwrap();
    // the middle of the zone, x 500000, is the middle of the window
    let window = Bbox::new(372_000.0, 5_072_000.0, 628_000.0, 5_328_000.0);
    let request = WindowReq {
        bbox: window,
        resolution: 1000.0,
        time: None,
    };
    let chunk = engine.pull(slope, request).await.unwrap();
    let band = chunk.raster().unwrap().bands.band(0).unwrap();
    let slopes = band.to_raster().unwrap();
    assert_eq!(slopes.data().len(), 65536);
    let level = slopes
        .data()
        .iter()
        .filter(|slope| slope.abs() < 1e-6)
        .count();
    assert_eq!(level, 65536);
}

#[tokio::test]
async fn a_globe_in_web_mercator_ends_at_180_degrees() {
    let mut graph = Graph::new();
    let globe = graph.add_source(Box::new(globe_source(500.0)));
    let mercator = graph.add_transform(globe, Box::new(Reproject::new(Crs::web_mercator())));
    let engine = Engine::new(graph, 64 << 20).unwrap();
    let bounds = engine.data_bounds(mercator).unwrap();
    // half the equator of a sphere with a radius of 6378137 m
    let half = std::f64::consts::PI * 6_378_137.0;
    for (edge, expected) in [
        (bounds.min_x, -half),
        (bounds.min_y, -half),
        (bounds.max_x, half),
        (bounds.max_y, half),
    ] {
        assert!((edge - expected).abs() < 0.01, "{bounds:?}");
    }
}
