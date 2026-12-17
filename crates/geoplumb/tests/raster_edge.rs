use geoplumb::caps::{Constraint, ValueKind};
use geoplumb::elements::{
    Aspect, CogSrc, Combine, Contours, Focal, FocalOp, GridResampling, Hillshade, MeanShift,
    Mosaic, Polygonize, Reproject, RuggednessAlgorithm, Slope, TerrainIndex, TerrainIndexBand,
    Texture,
};
use geoplumb::resample::{Footprint, Kernel, Resampling};
use geoplumb::window::GridSpec;
use geoplumb::zonal::window_statistics;
use geoplumb::{Bbox, Chunk, Crs, Engine, Graph, NodeId, Source, Transform, WindowReq};
use terrano_core::{BinaryOp, CogParams, Raster, SampleFormat, write_cog};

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
    let float_output_ops: [(&str, Build); 6] = [
        ("focal", || Box::new(Focal::new(FocalOp::Mean, 2))),
        ("slope", || Box::new(Slope::default())),
        ("aspect", || Box::new(Aspect::default())),
        ("hillshade", || Box::new(Hillshade::new(315.0, 45.0))),
        ("mean_shift", || Box::new(MeanShift::new(2, 10.0).unwrap())),
        ("texture", || {
            Box::new(Texture::new(90.0, 140.0, 8, 2, [1, 1]).unwrap())
        }),
    ];
    for (name, build) in float_output_ops {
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
