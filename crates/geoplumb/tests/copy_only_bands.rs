use std::io::Cursor;
use std::path::Path;
use std::sync::Arc;

use geoplumb::caps::{Dtype, RasterCaps, ValueKind, gdal_type_name};
use geoplumb::element::Transform;
use geoplumb::elements::algebra::AlgebraOp;
use geoplumb::elements::{
    Cast, CogSrc, Hillshade, LinearScale, MapAlgebra, Mosaic, OutputNodata, Translate,
    TranslateOptions, VrtSrc, write_netcdf, write_zarr,
};
use geoplumb::export::{ExportGrid, TiffOptions, write_geotiff};
use geoplumb::{Bbox, Caps, Engine, Error, Graph, NodeId, RasterChunk, WindowReq};
use terrano_core::{
    CogParams, CogReader, Complex, Compression, GeoKeyDirectory, Nodata, SampleFormat, SampleGrid,
    TypedBand, typed_tile_bytes, write_cog_tiles,
};

const COLUMNS: usize = 520;
const ROWS: usize = 140;
const CELL: f64 = 10.0;
const CACHE_BYTES: usize = 64 << 20;
const WEST: f64 = 500_000.0;
const NORTH: f64 = 5_000_000.0;
const I64_NODATA: i64 = i64::MIN + 1;
const U64_NODATA: u64 = u64::MAX - 1;

fn bits(column: usize, row: usize) -> u64 {
    ((row * COLUMNS + column) as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)
}

fn samples<T>(value: impl Fn(u64) -> T) -> SampleGrid<T> {
    let values = (0..COLUMNS * ROWS)
        .map(|index| value(bits(index % COLUMNS, index / COLUMNS)))
        .collect();
    SampleGrid::new(COLUMNS, ROWS, CELL, values).unwrap()
}

fn i64_band() -> TypedBand {
    TypedBand::I64 {
        samples: samples(|bits| match bits % 9 {
            0 => I64_NODATA,
            1 => i64::MAX,
            2 => (1 << 53) + 1,
            _ => bits as i64,
        }),
        nodata: Some(I64_NODATA),
    }
}

fn copy_only_bands() -> Vec<TypedBand> {
    let half = |bits: u64| (bits >> 32) as u32;
    vec![
        i64_band(),
        TypedBand::U64 {
            samples: samples(|bits| if bits % 9 == 0 { U64_NODATA } else { bits }),
            nodata: Some(U64_NODATA),
        },
        TypedBand::CI16 {
            samples: samples(|bits| Complex {
                real: half(bits) as i16,
                imaginary: bits as i16,
            }),
            nodata: Some(-9999.0),
        },
        TypedBand::CI32 {
            samples: samples(|bits| Complex {
                real: half(bits) as i32,
                imaginary: bits as i32,
            }),
            nodata: None,
        },
        TypedBand::CF32 {
            samples: samples(|bits| Complex {
                real: half(bits) as f32,
                imaginary: -(bits as u32 as f32),
            }),
            nodata: Some(0.1),
        },
        TypedBand::CF64 {
            samples: samples(|bits| Complex {
                real: f64::from(half(bits)) / 3.0,
                imaginary: f64::from(bits as u32) / -7.0,
            }),
            nodata: None,
        },
    ]
}

fn cog_file(directory: &Path, band: &TypedBand) -> std::path::PathBuf {
    let params = CogParams {
        tile_width: 256,
        tile_height: 256,
        overview_levels: 0,
        geo_keys: GeoKeyDirectory::projected(32632),
        origin_x: WEST,
        origin_y: NORTH,
        pixel_width: CELL,
        pixel_height: CELL,
        compression: Compression::Deflate,
        format: band.format(),
        nodata: band.declared_nodata(),
        ..CogParams::default()
    };
    let mut bytes = Cursor::new(Vec::new());
    let band = std::slice::from_ref(band);
    let tile = |_, column, row| typed_tile_bytes(band, column, row, &params);
    write_cog_tiles(COLUMNS, ROWS, 1, &params, tile, &mut bytes).unwrap();
    let path = directory.join(format!("{}.tif", params.format.name()));
    std::fs::write(&path, bytes.into_inner()).unwrap();
    path
}

fn cog_graph(path: &Path) -> (Graph, NodeId) {
    let mut graph = Graph::new();
    let source = CogSrc::open_file(path, ValueKind::Continuous, None).unwrap();
    let node = graph.add_source(Box::new(source));
    (graph, node)
}

fn window(column: i64, row: i64, columns: i64, rows: i64, resolution: f64) -> WindowReq {
    let x = |column: i64| WEST + column as f64 * CELL;
    let y = |row: i64| NORTH - row as f64 * CELL;
    WindowReq {
        bbox: Bbox::new(x(column), y(row + rows), x(column + columns), y(row)),
        resolution,
        time: None,
    }
}

async fn stored(engine: &Engine, node: NodeId, request: WindowReq) -> RasterChunk {
    let pulled = engine.pull_as_stored(node, request).await.unwrap();
    pulled.into_raster().unwrap()
}

fn sample_text(band: &TypedBand, index: usize) -> String {
    match band {
        TypedBand::I64 { samples, .. } => samples.values()[index].to_string(),
        TypedBand::U64 { samples, .. } => samples.values()[index].to_string(),
        TypedBand::CI16 { samples, .. } => format!("{:?}", samples.values()[index]),
        TypedBand::CI32 { samples, .. } => format!("{:?}", samples.values()[index]),
        TypedBand::CF32 { samples, .. } => format!("{:?}", samples.values()[index]),
        TypedBand::CF64 { samples, .. } => format!("{:?}", samples.values()[index]),
        other => panic!("{} is no copy-only format", other.format().name()),
    }
}

fn absent_text(band: &TypedBand) -> String {
    match (band.format(), band.declared_nodata()) {
        (SampleFormat::I64 | SampleFormat::U64, Some(nodata)) => nodata.to_string(),
        (SampleFormat::CI16, _) => "Complex { real: -9999, imaginary: 0 }".into(),
        (SampleFormat::CI32, _) => "Complex { real: 0, imaginary: 0 }".into(),
        (SampleFormat::CF32, _) => "Complex { real: 0.1, imaginary: 0.0 }".into(),
        (SampleFormat::CF64, _) => "Complex { real: 0.0, imaginary: 0.0 }".into(),
        (other, nodata) => panic!("{} {nodata:?}", other.name()),
    }
}

fn assert_cells(read: &TypedBand, written: &TypedBand, place: impl Fn(usize, usize) -> (i64, i64)) {
    assert_eq!(Dtype::of(read), Dtype::of(written));
    for index in 0..read.width() * read.height() {
        let (column, row) = place(index % read.width(), index / read.width());
        let inside = (0..COLUMNS as i64).contains(&column) && (0..ROWS as i64).contains(&row);
        let want = match inside {
            true => sample_text(written, row as usize * COLUMNS + column as usize),
            false => absent_text(written),
        };
        assert_eq!(
            sample_text(read, index),
            want,
            "{} cell {column}, {row}",
            written.format().name()
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn windows_of_a_copy_only_cog_keep_every_bit_and_fill_past_its_edge() {
    let directory = tempfile::tempdir().unwrap();
    for band in copy_only_bands() {
        let (graph, node) = cog_graph(&cog_file(directory.path(), &band));
        let engine = Engine::new(graph, CACHE_BYTES).unwrap();
        let inside = stored(&engine, node, window(130, 20, 300, 110, CELL)).await;
        assert_cells(&inside.bands.bands()[0], &band, |column, row| {
            (130 + column as i64, 20 + row as i64)
        });
        let edge = stored(&engine, node, window(490, -20, 80, 60, CELL)).await;
        assert_cells(&edge.bands.bands()[0], &band, |column, row| {
            (490 + column as i64, row as i64 - 20)
        });
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_export_keeps_every_bit_and_its_overviews_take_the_upper_left_cells() {
    let directory = tempfile::tempdir().unwrap();
    for band in copy_only_bands() {
        let (graph, node) = cog_graph(&cog_file(directory.path(), &band));
        let engine = Arc::new(Engine::new(graph, CACHE_BYTES).unwrap());
        let grid = ExportGrid {
            origin_x: WEST,
            origin_y: NORTH,
            pixel_size: CELL,
            cols: COLUMNS,
            rows: ROWS,
        };
        let options = TiffOptions::DEFLATE_COG;
        let out = Cursor::new(Vec::new());
        let written = write_geotiff(engine, node, grid, None, options, out)
            .await
            .unwrap();
        let bytes = written.tiff.into_inner();
        let reader = CogReader::open(bytes.as_slice()).unwrap();
        assert_eq!(reader.levels().len(), 2);
        for (level, factor) in [(0, 1), (1, 2)] {
            assert_eq!(reader.levels()[level].nodata(), band.declared_nodata());
            let (columns, rows) = (COLUMNS / factor, ROWS / factor);
            let read = reader.read_window_typed(level, 0, 0, columns, rows);
            assert_cells(&read.unwrap()[0], &band, |column, row| {
                ((column * factor) as i64, (row * factor) as i64)
            });
        }
    }
}

#[test]
fn every_op_refuses_a_copy_only_band_when_the_graph_is_solved() {
    let directory = tempfile::tempdir().unwrap();
    let ops: [fn() -> Box<dyn Transform>; 3] = [
        || Box::new(Cast::new(Dtype::F64.into())),
        || {
            Box::new(MapAlgebra::new(AlgebraOp::Reclassify(vec![(
                0.0, 1.0, 1.0,
            )])))
        },
        || Box::new(Hillshade::new(315.0, 45.0)),
    ];
    for band in copy_only_bands() {
        let path = cog_file(directory.path(), &band);
        let refused = |graph: Graph| {
            let error = Engine::new(graph, CACHE_BYTES).err().expect("a refusal");
            assert!(matches!(error, Error::CopyOnlyBands { .. }), "{error}");
            let name = gdal_type_name(band.format());
            assert!(error.to_string().contains(name), "{error}");
        };
        for op in ops {
            let (mut graph, node) = cog_graph(&path);
            graph.add_transform(node, op());
            refused(graph);
        }
        let (mut graph, node) = cog_graph(&path);
        graph.add_fanin(&[node, node], Box::new(Mosaic::default()));
        refused(graph);
    }
}

#[tokio::test]
async fn a_pull_for_anything_but_an_export_refuses_a_copy_only_band() {
    let directory = tempfile::tempdir().unwrap();
    let (graph, node) = cog_graph(&cog_file(directory.path(), &i64_band()));
    let engine = Engine::new(graph, CACHE_BYTES).unwrap();
    let error = engine.pull(node, window(0, 0, 10, 10, CELL)).await;
    assert!(error.unwrap_err().to_string().contains("Int64"));
}

fn caps_of(path: &Path) -> RasterCaps {
    let (graph, node) = cog_graph(path);
    let Caps::Raster(caps) = Engine::new(graph, CACHE_BYTES).unwrap().caps(node).clone() else {
        panic!("a cog is a raster");
    };
    caps
}

#[tokio::test(flavor = "multi_thread")]
async fn translate_relabels_the_nodata_of_a_copy_only_band_and_converts_no_cell() {
    let directory = tempfile::tempdir().unwrap();
    let band = i64_band();
    let path = cog_file(directory.path(), &band);
    let caps = caps_of(&path);
    let options = |format, scales, nodata| TranslateOptions {
        bands: vec![0, 0],
        format,
        scales,
        nodata,
    };
    let nodata = OutputNodata::Value(i64::MAX.to_string());
    let translate = Translate::new(&caps, options(Some(SampleFormat::I64), None, nodata)).unwrap();
    let (mut graph, node) = cog_graph(&path);
    let translated = graph.add_transform(node, Box::new(translate));
    let engine = Engine::new(graph, CACHE_BYTES).unwrap();
    let chunk = stored(&engine, translated, window(0, 0, 300, 130, CELL)).await;
    let TypedBand::I64 { samples, .. } = band else {
        panic!("an i64 band");
    };
    let relabelled = TypedBand::I64 {
        samples,
        nodata: Some(i64::MAX),
    };
    assert_eq!(chunk.bands.band_count(), 2);
    for read in chunk.bands.bands() {
        assert_cells(read, &relabelled, |column, row| (column as i64, row as i64));
    }

    let unit = LinearScale {
        multiply: 1.0,
        add: 0.0,
    };
    let past_i64 = OutputNodata::Value("9223372036854775808".into());
    for refused in [
        options(Some(SampleFormat::F64), None, OutputNodata::Source),
        options(None, Some(vec![unit; 2]), OutputNodata::Source),
        options(None, None, past_i64),
    ] {
        let error = Translate::new(&caps, refused).err().expect("a refusal");
        assert!(error.to_string().contains("Int64"), "{error}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_vrt_lays_copy_only_files_over_each_other_and_skips_their_nodata() {
    let directory = tempfile::tempdir().unwrap();
    let band = i64_band();
    cog_file(directory.path(), &band);
    let source = |source_column: usize, column: usize| {
        format!(
            "<ComplexSource><SourceFilename relativeToVRT=\"1\">i64.tif</SourceFilename>\
             <SourceBand>1</SourceBand>\
             <SrcRect xOff=\"{source_column}\" yOff=\"0\" xSize=\"200\" ySize=\"100\"/>\
             <DstRect xOff=\"{column}\" yOff=\"0\" xSize=\"200\" ySize=\"100\"/>\
             <NODATA>{I64_NODATA}</NODATA></ComplexSource>"
        )
    };
    let vrt = |data_type: &str, scale: &str| {
        let sources = source(0, 0) + &source(300, 100);
        format!(
            "<VRTDataset rasterXSize=\"320\" rasterYSize=\"100\"><SRS>EPSG:32632</SRS>\
             <GeoTransform>{WEST}, {CELL}, 0, {NORTH}, 0, -{CELL}</GeoTransform>\
             <VRTRasterBand dataType=\"{data_type}\" band=\"1\">\
             <NoDataValue>{I64_NODATA}</NoDataValue>{}</VRTRasterBand></VRTDataset>",
            sources.replace("</NODATA>", &format!("</NODATA>{scale}"))
        )
    };
    let path = directory.path().join("mosaic.vrt");
    std::fs::write(&path, vrt("Int64", "")).unwrap();
    let mut graph = Graph::new();
    let source = VrtSrc::open(&path, ValueKind::Continuous).unwrap();
    let node = graph.add_source(Box::new(source));
    let engine = Engine::new(graph, CACHE_BYTES).unwrap();
    let chunk = stored(&engine, node, window(0, 0, 320, 100, CELL)).await;
    let absent = |column: usize, row: usize| band.is_absent(row * COLUMNS + column);
    assert_cells(&chunk.bands.bands()[0], &band, |column, row| {
        let over = (100..300).contains(&column) && !absent(column + 200, row);
        match (over, column < 200) {
            (true, _) => (column as i64 + 200, row as i64),
            (false, true) => (column as i64, row as i64),
            (false, false) => (-1, -1),
        }
    });

    for (data_type, scale) in [("Float64", ""), ("Int64", "<ScaleRatio>2</ScaleRatio>")] {
        std::fs::write(&path, vrt(data_type, scale)).unwrap();
        let error = VrtSrc::open(&path, ValueKind::Continuous)
            .err()
            .expect("a refusal");
        assert!(error.to_string().contains("Int64"), "{error}");
    }
}

#[tokio::test]
async fn netcdf_and_zarr_refuse_the_complex_types_they_lack_before_writing_cells() {
    let directory = tempfile::tempdir().unwrap();
    let grid = ExportGrid {
        origin_x: WEST,
        origin_y: NORTH,
        pixel_size: CELL,
        cols: COLUMNS,
        rows: ROWS,
    };
    let integers = copy_only_bands().swap_remove(2);
    assert_eq!(integers.declared_nodata(), Some(Nodata::F64(-9999.0)));
    let (graph, node) = cog_graph(&cog_file(directory.path(), &integers));
    let engine = Engine::new(graph, CACHE_BYTES).unwrap();
    let mut netcdf = Cursor::new(Vec::new());
    let error = write_netcdf(&engine, node, grid, None, &mut netcdf).await;
    assert!(error.unwrap_err().to_string().contains("CInt16"));
    assert!(netcdf.into_inner().is_empty());
    let store = directory.path().join("refused.zarr");
    let error = write_zarr(&engine, node, grid, None, &store).await;
    assert!(error.unwrap_err().to_string().contains("CInt16"));
}
