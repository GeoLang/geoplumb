use std::io::{Cursor, Seek, SeekFrom, Write};
use std::sync::Arc;
use std::time::Duration;

use futures::future::BoxFuture;
use geoplumb::caps::{
    BandDtypes, BandKinds, CapsPattern, CapsSet, Constraint, Dtype, RasterPattern, ResRange,
    SetField, ValueKind,
};
use geoplumb::element::Source;
use geoplumb::elements::{Cast, CogSrc, RasterSrc, Slope};
use geoplumb::export::{
    COG_TILE_PX, ExportGrid, ImageFormat, TiffLayout, TiffOptions, encoded_image, write_geotiff,
};
use geoplumb::resample::resample_to_grid;
use geoplumb::window::GridSpec;
use geoplumb::{Chunk, Crs, Engine, Graph, NodeId, RasterChunk, WindowReq};
use projicio_core::iso19111::Criterion;
use terrano_core::{
    BandedRaster, CogReader, Compression, GT_RASTER_TYPE_KEY, Predictor, Raster, TypedBand,
};
use tokio::sync::{Semaphore, mpsc, oneshot};

const W: usize = 1200;
const H: usize = 800;
const ORIGIN_X: f64 = 380_000.0;
const ORIGIN_Y: f64 = 5_190_000.0;
const CELL: f64 = 10.0;
fn utm_32n() -> Crs {
    Crs::from_epsg(32632).unwrap()
}

const CODES: [f64; 4] = [10.0, 20.0, 30.0, 80.0];

// 1100 x 700 is no multiple of 512, so the edge tiles of every level are part padding
fn export_grid() -> ExportGrid {
    ExportGrid {
        origin_x: ORIGIN_X,
        origin_y: ORIGIN_Y,
        pixel_size: CELL,
        cols: 1100,
        rows: 700,
    }
}

fn rough_dem(band: usize) -> Raster {
    let mut data = Vec::with_capacity(W * H);
    for row in 0..H {
        for col in 0..W {
            let value = if row < 9 && col < 13 {
                f64::NAN
            } else {
                1000.0 * band as f64
                    + 500.0
                    + 120.0 * (col as f64 * 0.9).sin() * (row as f64 * 0.7).cos()
                    + 0.05 * col as f64
            };
            data.push(value);
        }
    }
    Raster::from_vec(W, H, data, CELL, f64::NAN).unwrap()
}

fn class_map() -> Raster {
    let mut data = Vec::with_capacity(W * H);
    for row in 0..H {
        for col in 0..W {
            let code = if row < 5 && col < 7 {
                f64::NAN
            } else {
                CODES[(col / 37 + row / 23 + col / 5 % 2 + row % 3) % CODES.len()]
            };
            data.push(code);
        }
    }
    Raster::from_vec(W, H, data, CELL, f64::NAN).unwrap()
}

fn graph_over(bands: Vec<Raster>, value_kind: ValueKind) -> (Graph, NodeId) {
    let src = RasterSrc::new(
        BandedRaster::new(bands).unwrap(),
        ORIGIN_X,
        ORIGIN_Y,
        utm_32n(),
        value_kind,
    );
    let mut graph = Graph::new();
    let node = graph.add_source(Box::new(src));
    (graph, node)
}

fn engine_over(bands: Vec<Raster>, value_kind: ValueKind) -> (Arc<Engine>, NodeId) {
    let (graph, node) = graph_over(bands, value_kind);
    (Arc::new(Engine::new(graph, 256 << 20).unwrap()), node)
}

async fn export(engine: &Arc<Engine>, node: NodeId) -> Vec<u8> {
    write_geotiff(
        Arc::clone(engine),
        node,
        export_grid(),
        None,
        TiffOptions::DEFLATE_COG,
        Cursor::new(Vec::new()),
    )
    .await
    .expect("the export must write")
    .tiff
    .into_inner()
}

async fn engine_at(
    engine: &Engine,
    node: NodeId,
    grid: ExportGrid,
    value_kind: ValueKind,
) -> RasterChunk {
    let bbox = grid.bbox();
    let pulled = engine
        .pull(
            node,
            WindowReq {
                bbox,
                resolution: grid.pixel_size,
                time: None,
            },
        )
        .await
        .unwrap();
    resample_to_grid(
        pulled.raster().unwrap(),
        &bbox,
        grid.cols,
        grid.rows,
        &BandKinds::from(value_kind),
    )
    .unwrap()
}

fn written_level(bytes: &[u8], level: usize) -> BandedRaster {
    let reader = CogReader::open(bytes).unwrap();
    let shape = &reader.levels()[level];
    reader
        .read_window_bands(level, 0, 0, shape.width, shape.height)
        .unwrap()
}

fn assert_same_pixels(written: &Raster, expected: &Raster, what: &str) {
    assert_eq!(
        (written.width(), written.height()),
        (expected.width(), expected.height()),
        "{what}: shape"
    );
    let mut valid = 0;
    for (index, (got, want)) in written.data().iter().zip(expected.data()).enumerate() {
        if expected.is_nodata(*want) {
            assert!(
                got.is_nan(),
                "{what}: pixel {index} is {got}, expected nodata"
            );
            continue;
        }
        assert!(
            (got - want).abs() <= 1e-9 * want.abs().max(1.0),
            "{what}: pixel {index} is {got}, expected {want}"
        );
        valid += 1;
    }
    assert!(valid > 0, "{what}: no valid pixel to compare");
}

fn two_by_two_means(level: &Raster) -> Vec<f64> {
    let (cols, rows) = (level.width().div_ceil(2), level.height().div_ceil(2));
    let mut means = Vec::with_capacity(cols * rows);
    for row in 0..rows {
        for col in 0..cols {
            let block: Vec<f64> = [(0usize, 0usize), (0, 1), (1, 0), (1, 1)]
                .into_iter()
                .filter_map(|(down, across)| level.get(2 * row + down, 2 * col + across))
                .filter(|value| value.is_finite())
                .collect();
            let mean = block.iter().sum::<f64>() / block.len() as f64;
            means.push(mean);
        }
    }
    means
}

#[tokio::test(flavor = "multi_thread")]
async fn the_base_level_is_the_engine_pull_resampled_onto_the_grid() {
    let (engine, node) = engine_over(vec![rough_dem(0)], ValueKind::Continuous);
    let bytes = export(&engine, node).await;

    let reader = CogReader::open(bytes.as_slice()).unwrap();
    let meta = reader.meta().unwrap();
    assert_eq!(meta.geo_keys.epsg(), Some(32632));
    assert_eq!((meta.origin_x, meta.origin_y), (ORIGIN_X, ORIGIN_Y));
    assert_eq!((meta.pixel_width, meta.pixel_height), (CELL, CELL));

    let expected = engine_at(&engine, node, export_grid(), ValueKind::Continuous).await;
    assert_same_pixels(
        &written_level(&bytes, 0).bands()[0],
        &expected.bands.bands()[0].to_raster().unwrap(),
        "base level",
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_plain_geotiff_holds_the_base_level_in_strips_and_in_tiles() {
    let (engine, node) = engine_over(vec![rough_dem(0), rough_dem(1)], ValueKind::Continuous);
    let expected = engine_at(&engine, node, export_grid(), ValueKind::Continuous).await;
    for layout in [TiffLayout::Striped, TiffLayout::Tiled] {
        let options = TiffOptions {
            layout,
            compression: Compression::Lzw,
            predictor: Predictor::FloatingPoint,
        };
        let bytes = write_geotiff(
            Arc::clone(&engine),
            node,
            export_grid(),
            None,
            options,
            Cursor::new(Vec::new()),
        )
        .await
        .unwrap()
        .tiff
        .into_inner();
        let reader = CogReader::open(bytes.as_slice()).unwrap();
        assert_eq!(reader.levels().len(), 1, "{layout:?}: overviews");
        let base = &reader.levels()[0];
        // tiff compression 5 is lzw and predictor 3 is floating point
        assert_eq!((base.compression(), base.predictor()), (5, 3), "{layout:?}");
        let written = written_level(&bytes, 0);
        for band in 0..2 {
            assert_same_pixels(
                &written.bands()[band],
                &expected.bands.bands()[band].to_raster().unwrap(),
                &format!("{layout:?} band {band}"),
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_png_holds_every_cell_and_its_aux_xml_the_georeferencing() {
    let (mut graph, classes) = graph_over(vec![class_map()], ValueKind::Categorical);
    let byte_dtype = Dtype::U8 { nodata: Some(0) };
    let bytes = graph.add_transform(classes, Box::new(Cast::new(BandDtypes::from(byte_dtype))));
    let engine = Engine::new(graph, 256 << 20).unwrap();
    let encoded = encoded_image(&engine, bytes, export_grid(), None, ImageFormat::Png)
        .await
        .unwrap();

    let mut decoder = png::Decoder::new(Cursor::new(&encoded.image))
        .read_info()
        .unwrap();
    let mut pixels = vec![0; decoder.output_buffer_size().unwrap()];
    let frame = decoder.next_frame(&mut pixels).unwrap();
    assert_eq!(
        (frame.width, frame.height, frame.color_type, frame.bit_depth),
        (1100, 700, png::ColorType::Grayscale, png::BitDepth::Eight)
    );
    let expected = engine_at(&engine, bytes, export_grid(), ValueKind::Categorical).await;
    let TypedBand::U8 { samples, .. } = &expected.bands.bands()[0] else {
        panic!("the cast gives a u8 band");
    };
    assert_eq!(&pixels[..frame.buffer_size()], samples.values());
    assert!(
        samples.values().contains(&0),
        "the class map has nodata cells"
    );

    assert_eq!(
        encoded.aux_xml,
        "<PAMDataset>\n  <SRS>EPSG:32632</SRS>\n  <GeoTransform>380000, 10, 0, 5190000, 0, -10</GeoTransform>\n  \
         <PAMRasterBand band=\"1\">\n    <NoDataValue>0</NoDataValue>\n  </PAMRasterBand>\n</PAMDataset>\n"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn every_overview_is_pulled_from_the_engine_at_its_own_resolution() {
    let (mut graph, dem) = graph_over(vec![rough_dem(0)], ValueKind::Continuous);
    let slope = graph.add_transform(dem, Box::new(Slope::default()));
    let engine = Arc::new(Engine::new(graph, 256 << 20).unwrap());
    let bytes = export(&engine, slope).await;

    let levels = CogReader::open(bytes.as_slice()).unwrap().levels().len();
    assert_eq!(levels, 3, "1100 px wide wants two overviews");
    for level in 0..levels {
        let expected = engine_at(
            &engine,
            slope,
            export_grid().level(level),
            ValueKind::Continuous,
        )
        .await;
        assert_same_pixels(
            &written_level(&bytes, level).bands()[0],
            &expected.bands.bands()[0].to_raster().unwrap(),
            &format!("level {level}"),
        );
    }

    // slope is not linear in elevation, so a block mean of the fine slopes is not the coarse slope
    let base = written_level(&bytes, 0);
    let overview = written_level(&bytes, 1);
    let largest_gap = two_by_two_means(&base.bands()[0])
        .iter()
        .zip(overview.bands()[0].data())
        .filter(|(mean, pulled)| mean.is_finite() && pulled.is_finite())
        .map(|(mean, pulled)| (mean - pulled).abs())
        .fold(0.0, f64::max);
    assert!(
        largest_gap > 1.0,
        "the overview is within {largest_gap} degrees of the averaged base level"
    );
}

fn off_code_count(bytes: &[u8], level: usize) -> usize {
    written_level(bytes, level).bands()[0]
        .data()
        .iter()
        .filter(|value| !value.is_nan() && !CODES.contains(value))
        .count()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_categorical_export_holds_only_codes_at_every_level() {
    let (engine, node) = engine_over(vec![class_map()], ValueKind::Categorical);
    let bytes = export(&engine, node).await;

    let levels = CogReader::open(bytes.as_slice()).unwrap().levels().len();
    assert_eq!(levels, 3);
    for level in 0..levels {
        let written = written_level(&bytes, level);
        assert_eq!(
            off_code_count(&bytes, level),
            0,
            "level {level} holds blended codes"
        );
        let expected = engine_at(
            &engine,
            node,
            export_grid().level(level),
            ValueKind::Categorical,
        )
        .await;
        assert_same_pixels(
            &written.bands()[0],
            &expected.bands.bands()[0].to_raster().unwrap(),
            &format!("level {level}"),
        );
    }

    let blended = two_by_two_means(&written_level(&bytes, 0).bands()[0])
        .iter()
        .filter(|mean| mean.is_finite() && !CODES.contains(mean))
        .count();
    assert!(blended > 0, "averaging this fixture blends no codes");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_export_off_the_source_grid_resamples_by_the_value_kind() {
    // half a cell off the source origin and 15 m pixels over 10 m cells, so every tile is resampled
    let grid = ExportGrid {
        origin_x: ORIGIN_X + CELL / 2.0,
        origin_y: ORIGIN_Y - CELL / 2.0,
        pixel_size: 15.0,
        cols: 700,
        rows: 500,
    };
    let mut off_codes = Vec::new();
    for value_kind in [ValueKind::Categorical, ValueKind::Continuous] {
        let (engine, node) = engine_over(vec![class_map()], value_kind);
        let bytes = write_geotiff(
            engine,
            node,
            grid,
            None,
            TiffOptions::DEFLATE_COG,
            Cursor::new(Vec::new()),
        )
        .await
        .expect("the export must write")
        .tiff
        .into_inner();
        let levels = CogReader::open(bytes.as_slice()).unwrap().levels().len();
        assert!(levels > 1, "{levels} levels");
        let per_level: Vec<usize> = (0..levels)
            .map(|level| off_code_count(&bytes, level))
            .collect();
        off_codes.push(per_level);
    }
    assert!(
        off_codes[0].iter().all(|count| *count == 0),
        "categorical export blends codes: {:?}",
        off_codes[0]
    );
    assert!(
        off_codes[1][0] > 0,
        "the continuous control blends no codes, so the check shows nothing"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_multi_band_export_keeps_its_band_order() {
    let (engine, node) = engine_over(
        vec![rough_dem(0), rough_dem(1), rough_dem(2)],
        ValueKind::Continuous,
    );
    let bytes = export(&engine, node).await;

    let reader = CogReader::open(bytes.as_slice()).unwrap();
    assert_eq!(reader.levels()[0].samples, 3);
    for level in 0..reader.levels().len() {
        let written = written_level(&bytes, level);
        let first = written.bands()[0].data();
        for band in 1..3 {
            let mut checked = 0;
            for (base, lifted) in first.iter().zip(written.bands()[band].data()) {
                if !base.is_finite() {
                    assert!(
                        lifted.is_nan(),
                        "level {level} band {band} has a value in a hole"
                    );
                    continue;
                }
                assert!(
                    (lifted - base - 1000.0 * band as f64).abs() < 1e-6,
                    "level {level} band {band}: {lifted} over {base}"
                );
                checked += 1;
            }
            assert!(checked > 0, "level {level} band {band} holds no value");
        }
    }
}

// gdal_create -a_srs "+proj=eqearth +datum=WGS84" writes this WKT to the .aux.xml, GDAL 3.13.3
const EQUAL_EARTH_WKT: &str = r#"PROJCRS["unknown",BASEGEOGCRS["unknown",DATUM["World Geodetic System 1984",ELLIPSOID["WGS 84",6378137,298.257223563,LENGTHUNIT["metre",1]],ID["EPSG",6326]],PRIMEM["Greenwich",0,ANGLEUNIT["degree",0.0174532925199433],ID["EPSG",8901]]],CONVERSION["unknown",METHOD["Equal Earth",ID["EPSG",1078]],PARAMETER["Longitude of natural origin",0,ANGLEUNIT["degree",0.0174532925199433],ID["EPSG",8802]],PARAMETER["False easting",0,LENGTHUNIT["metre",1],ID["EPSG",8806]],PARAMETER["False northing",0,LENGTHUNIT["metre",1],ID["EPSG",8807]]],CS[Cartesian,2],AXIS["(E)",east,ORDER[1],LENGTHUNIT["metre",1,ID["EPSG",9001]]],AXIS["(N)",north,ORDER[2],LENGTHUNIT["metre",1,ID["EPSG",9001]]]]"#;

#[tokio::test(flavor = "multi_thread")]
async fn a_crs_without_geokeys_is_written_to_the_aux_xml() {
    let crs = Crs::parse(EQUAL_EARTH_WKT).unwrap();
    let src = RasterSrc::new(
        BandedRaster::new(vec![rough_dem(0)]).unwrap(),
        ORIGIN_X,
        ORIGIN_Y,
        crs.clone(),
        ValueKind::Continuous,
    );
    let mut graph = Graph::new();
    let node = graph.add_source(Box::new(src));
    let engine = Arc::new(Engine::new(graph, 256 << 20).unwrap());
    let written = write_geotiff(
        engine,
        node,
        export_grid(),
        None,
        TiffOptions::DEFLATE_COG,
        Cursor::new(Vec::new()),
    )
    .await
    .unwrap();

    let bytes = written.tiff.into_inner();
    let reader = CogReader::open(bytes.as_slice()).unwrap();
    let keys = &reader.meta().unwrap().geo_keys;
    assert!(
        keys.keys.iter().all(|key| key.id == GT_RASTER_TYPE_KEY),
        "{keys:?}"
    );
    let aux_xml = written.aux_xml.expect("an .aux.xml for the crs");
    let srs = aux_xml
        .split_once("<SRS>")
        .and_then(|(_, rest)| rest.split_once("</SRS>"))
        .expect("an SRS element")
        .0;
    let (written, read) = (
        crs.projicio().unwrap(),
        Crs::parse(srs).unwrap().projicio().unwrap(),
    );
    assert!(
        written.is_equivalent_to(&read, Criterion::Equivalent),
        "{written:?} read back as {read:?}"
    );
}

// a transverse mercator no epsg code matches, so the cog holds user-defined geokeys
const CUSTOM_TM_WKT: &str = r#"PROJCS["Custom TM",GEOGCS["WGS 84",DATUM["WGS_1984",SPHEROID["WGS 84",6378137,298.257223563]],PRIMEM["Greenwich",0],UNIT["degree",0.0174532925199433]],PROJECTION["Transverse_Mercator"],PARAMETER["latitude_of_origin",0],PARAMETER["central_meridian",9.5],PARAMETER["scale_factor",0.9996],PARAMETER["false_easting",400000],PARAMETER["false_northing",0],UNIT["metre",1]]"#;

#[tokio::test(flavor = "multi_thread")]
async fn a_cog_in_a_crs_without_a_code_reads_back_in_that_crs() {
    let crs = Crs::parse(CUSTOM_TM_WKT).unwrap();
    assert_eq!(crs.epsg(), None);
    let src = RasterSrc::new(
        BandedRaster::new(vec![rough_dem(0)]).unwrap(),
        ORIGIN_X,
        ORIGIN_Y,
        crs.clone(),
        ValueKind::Continuous,
    );
    let mut graph = Graph::new();
    let node = graph.add_source(Box::new(src));
    let engine = Arc::new(Engine::new(graph, 256 << 20).unwrap());
    let bytes: &'static [u8] = export(&engine, node).await.leak();
    assert_eq!(
        CogReader::open(bytes)
            .unwrap()
            .meta()
            .unwrap()
            .geo_keys
            .epsg(),
        None
    );

    let mut read_graph = Graph::new();
    let read_node = read_graph.add_source(Box::new(
        CogSrc::open(bytes, ValueKind::Continuous, None).unwrap(),
    ));
    let read_engine = Engine::new(read_graph, 64 << 20).unwrap();
    let read = read_engine.caps(read_node).crs();
    assert_eq!(read.epsg(), None);
    let (written, read) = (crs.projicio().unwrap(), read.projicio().unwrap());
    assert!(
        written.is_equivalent_to(&read, Criterion::Equivalent),
        "{written:?} read back as {read:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_grid_off_the_tile_size_keeps_the_pixels_of_its_edge_tiles() {
    let (engine, node) = engine_over(vec![class_map()], ValueKind::Categorical);
    let bytes = export(&engine, node).await;

    let reader = CogReader::open(bytes.as_slice()).unwrap();
    let shapes: Vec<(usize, usize)> = reader
        .levels()
        .iter()
        .map(|level| (level.width, level.height))
        .collect();
    assert_eq!(shapes, [(1100, 700), (550, 350), (275, 175)]);
    for level in reader.levels() {
        assert_eq!((level.tile_width, level.tile_height), (512, 512));
    }

    // the base level's corner tile holds the last 76 columns and 188 rows, the rest of it padding
    let corner = ExportGrid {
        origin_x: ORIGIN_X + 1024.0 * CELL,
        origin_y: ORIGIN_Y - 512.0 * CELL,
        pixel_size: CELL,
        cols: 76,
        rows: 188,
    };
    let written = reader.read_window_bands(0, 1024, 512, 76, 188).unwrap();
    let expected = engine_at(&engine, node, corner, ValueKind::Categorical).await;
    assert_same_pixels(
        &written.bands()[0],
        &expected.bands.bands()[0].to_raster().unwrap(),
        "corner tile",
    );
}

struct GatedSrc {
    inner: RasterSrc,
    entered: mpsc::UnboundedSender<()>,
    closed_gate: Semaphore,
}

impl Source for GatedSrc {
    fn identity(&self) -> String {
        format!("GatedSrc {}", self.inner.identity())
    }

    fn constraint(&self) -> Constraint {
        Constraint::Produces(CapsSet::one(CapsPattern::Raster(RasterPattern {
            dtypes: SetField::one(BandDtypes::from(Dtype::F64)),
            bands: SetField::one(1),
            crs: SetField::one(utm_32n()),
            resolution: ResRange::at_least(CELL),
            chunk_px: SetField::one(COG_TILE_PX as u32),
            value_kinds: SetField::one(BandKinds::from(ValueKind::Continuous)),
            masked: SetField::one(false),
        })))
    }

    fn grid(&self) -> GridSpec {
        self.inner.grid()
    }

    fn read<'a>(&'a self, req: &'a WindowReq) -> BoxFuture<'a, geoplumb::Result<Chunk>> {
        Box::pin(async move {
            self.entered.send(()).unwrap();
            let _open = self.closed_gate.acquire().await.unwrap();
            self.inner.read(req).await
        })
    }
}

struct SignalOnDrop {
    bytes: Cursor<Vec<u8>>,
    dropped: Option<oneshot::Sender<()>>,
}

impl Write for SignalOnDrop {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.bytes.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.bytes.flush()
    }
}

impl Seek for SignalOnDrop {
    fn seek(&mut self, position: SeekFrom) -> std::io::Result<u64> {
        self.bytes.seek(position)
    }
}

impl Drop for SignalOnDrop {
    fn drop(&mut self) {
        if let Some(dropped) = self.dropped.take() {
            let _ = dropped.send(());
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dropped_export_stops_pulling_tiles() {
    let (entered_sender, mut entered) = mpsc::unbounded_channel();
    let src = GatedSrc {
        inner: RasterSrc::new(
            BandedRaster::new(vec![rough_dem(0)]).unwrap(),
            ORIGIN_X,
            ORIGIN_Y,
            utm_32n(),
            ValueKind::Continuous,
        ),
        entered: entered_sender,
        closed_gate: Semaphore::new(0),
    };
    let mut graph = Graph::new();
    let node = graph.add_source(Box::new(src));
    let engine = Arc::new(Engine::new(graph, 256 << 20).unwrap());
    // one overview tile and two base tiles, each exactly one 512 px source chunk
    let grid = ExportGrid {
        origin_x: ORIGIN_X,
        origin_y: ORIGIN_Y,
        pixel_size: CELL,
        cols: 1024,
        rows: 512,
    };
    let (dropped_sender, dropped) = oneshot::channel();
    let writer = SignalOnDrop {
        bytes: Cursor::new(Vec::new()),
        dropped: Some(dropped_sender),
    };
    let export = tokio::spawn(write_geotiff(
        engine,
        node,
        grid,
        None,
        TiffOptions::DEFLATE_COG,
        writer,
    ));

    entered.recv().await.unwrap();
    export.abort();
    assert!(export.await.is_err_and(|error| error.is_cancelled()));
    dropped.await.unwrap();
    // mpsc closes the channel once GatedSrc drops, after the last tile task holding the engine drops
    let every_pull_dropped = async { while entered.recv().await.is_some() {} };
    tokio::time::timeout(Duration::from_secs(10), every_pull_dropped)
        .await
        .expect("a tile pull kept running after the export was dropped");
}
