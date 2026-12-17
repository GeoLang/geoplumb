use std::path::Path;
use std::sync::Arc;

use geoplumb::caps::ValueKind;
use geoplumb::elements::{CogSrc, RasterSrc, SquareGridSrc, StoredRaster, VrtSrc};
use geoplumb::{Bbox, Crs, Engine, Graph, NodeId, RasterChunk, Source, StoredCells, WindowReq};
use terrano_core::{
    BandedRaster, CogParams, CogReader, EncodedTile, GeoKeyDirectory, Raster, SampleFormat,
    SampleGrid, TypedBand, cog_tile_order, encoded_mask_tile, encoded_tile, typed_tile_bytes,
    write_cog, write_cog_encoded_tiles,
};

const COLUMNS: usize = 300;
const ROWS: usize = 600;
// copernicus glo-30 north of 60 degrees has cells twice as wide as high
const TALL_TILE: [f64; 6] = [7.0, 0.002, 0.0, 61.0, 0.0, -0.001];
// 20 degrees clockwise, cells of 0.002 by 0.001
const ROTATED: [f64; 6] = [
    7.0,
    0.002 * 0.939_692_620_785_908_4,
    -0.001 * 0.342_020_143_325_668_7,
    61.0,
    -0.002 * 0.342_020_143_325_668_7,
    -0.001 * 0.939_692_620_785_908_4,
];

fn corner(geotransform: &[f64; 6], column: f64, row: f64) -> (f64, f64) {
    (
        geotransform[0] + column * geotransform[1] + row * geotransform[2],
        geotransform[3] + column * geotransform[4] + row * geotransform[5],
    )
}

fn cell_holding(geotransform: &[f64; 6], (x, y): (f64, f64)) -> Option<(usize, usize)> {
    let [west, a, b, north, c, d] = *geotransform;
    let determinant = a * d - b * c;
    let column = ((x - west) * d - (y - north) * b) / determinant;
    let row = ((y - north) * a - (x - west) * c) / determinant;
    let inside = (0.0..COLUMNS as f64).contains(&column) && (0.0..ROWS as f64).contains(&row);
    inside.then_some((column as usize, row as usize))
}

fn plane(x: f64, y: f64) -> f64 {
    1000.0 * (x - 7.0) + 3000.0 * (61.0 - y)
}

fn class_at(column: usize, row: usize) -> f64 {
    f64::from(((column * 7 + row * 13) % 251) as u8)
}

fn cells(value: impl Fn(usize, usize) -> f64) -> Raster {
    let values = (0..ROWS)
        .flat_map(|row| (0..COLUMNS).map(move |column| (column, row)))
        .map(|(column, row)| value(column, row))
        .collect();
    Raster::from_vec(COLUMNS, ROWS, values, 1.0, f64::NAN).unwrap()
}

fn plane_cells(geotransform: &[f64; 6]) -> Raster {
    cells(|column, row| {
        let (x, y) = corner(geotransform, column as f64 + 0.5, row as f64 + 0.5);
        plane(x, y)
    })
}

fn params(geotransform: &[f64; 6], overview_levels: u32) -> CogParams {
    CogParams {
        tile_width: 64,
        tile_height: 64,
        overview_levels,
        geo_keys: GeoKeyDirectory::geographic(4326),
        origin_x: geotransform[0],
        origin_y: geotransform[3],
        pixel_width: geotransform[1],
        pixel_height: -geotransform[5],
        ..CogParams::default()
    }
}

fn cog(raster: &Raster, params: &CogParams) -> &'static [u8] {
    let mut file = std::io::Cursor::new(Vec::new());
    write_cog(raster, params, &mut file).unwrap();
    file.into_inner().leak()
}

fn engine_over(source: Box<dyn Source>) -> (Engine, NodeId) {
    let mut graph = Graph::new();
    let node = graph.add_source(source);
    (Engine::new(graph, 64 << 20).unwrap(), node)
}

async fn pulled(engine: &Engine, node: NodeId, bbox: Bbox, level: i32) -> RasterChunk {
    let request = WindowReq {
        bbox,
        resolution: engine.grid(node).base_resolution * 2f64.powi(level),
        time: None,
    };
    engine
        .pull(node, request)
        .await
        .unwrap()
        .into_raster()
        .unwrap()
}

fn pixel_centers(chunk: &RasterChunk) -> Vec<(f64, f64)> {
    (0..chunk.height())
        .flat_map(|row| (0..chunk.width()).map(move |column| (column, row)))
        .map(|(column, row)| {
            (
                chunk.bbox.min_x + (column as f64 + 0.5) * chunk.resolution,
                chunk.bbox.max_y - (row as f64 + 0.5) * chunk.resolution,
            )
        })
        .collect()
}

fn assert_holds_the_plane(chunk: &RasterChunk, interior: &Bbox) {
    let band = chunk.bands.bands()[0].to_raster().unwrap();
    let mut compared = 0;
    for ((x, y), value) in pixel_centers(chunk).into_iter().zip(band.data()) {
        let inside =
            x > interior.min_x && x < interior.max_x && y > interior.min_y && y < interior.max_y;
        if inside {
            assert!(
                (value - plane(x, y)).abs() < 1e-6,
                "({x}, {y}) is {value}, the plane {}",
                plane(x, y)
            );
            compared += 1;
        }
    }
    assert!(compared > 500, "{compared} pixels compared");
}

#[tokio::test]
async fn a_cog_of_cells_twice_as_wide_as_high_reads_on_gdalwarps_square_grid() {
    let file = cog(&plane_cells(&TALL_TILE), &params(&TALL_TILE, 2));
    let source = CogSrc::open_cells(file, ValueKind::Continuous, None)
        .unwrap()
        .on_square_grid()
        .unwrap();
    let (engine, node) = engine_over(source);
    // gdalwarp -tr square: the raster's diagonal over the diagonal in cells, and sides rounded to whole pixels
    let resolution = 0.6f64.hypot(0.6) / 300f64.hypot(600.0);
    let side = (0.6 / resolution + 0.5).floor();
    let grid = engine.grid(node);
    assert_eq!((grid.origin_x, grid.origin_y), (7.0, 61.0));
    assert!((grid.base_resolution - resolution).abs() < 1e-15);
    let extent = engine.extent(node).unwrap();
    assert!((extent.width() / resolution - side).abs() < 1e-6);
    assert!((extent.height() / resolution - side).abs() < 1e-6);

    let interior = Bbox::new(7.0, 60.4, 7.6, 61.0).expand(-0.009);
    for level in [0, 1, 2, 3] {
        let chunk = pulled(&engine, node, extent, level).await;
        assert_holds_the_plane(&chunk, &interior);
    }
}

#[tokio::test]
async fn a_rotated_geotiff_reads_the_cell_under_each_square_pixel() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("rotated.tif");
    std::fs::write(&path, cog(&cells(class_at), &params(&TALL_TILE, 0))).unwrap();
    std::fs::write(
        directory.path().join("rotated.tif.aux.xml"),
        format!(
            "<PAMDataset><GeoTransform>{}</GeoTransform></PAMDataset>",
            ROTATED.map(|number| format!("{number:?}")).join(", ")
        ),
    )
    .unwrap();
    let source = CogSrc::open_file_cells(&path, ValueKind::Categorical, None)
        .unwrap()
        .on_square_grid()
        .unwrap();
    let (engine, node) = engine_over(source);
    let chunk = pulled(&engine, node, engine.extent(node).unwrap(), 0).await;
    let band = chunk.bands.bands()[0].to_raster().unwrap();
    let (mut inside, mut outside) = (0, 0);
    for (center, value) in pixel_centers(&chunk).into_iter().zip(band.data()) {
        match cell_holding(&ROTATED, center) {
            Some((column, row)) => {
                assert_eq!(*value, class_at(column, row), "at {center:?}");
                inside += 1;
            }
            None => {
                assert!(value.is_nan(), "{center:?} off the raster is {value}");
                outside += 1;
            }
        }
    }
    assert!(inside > 100_000 && outside > 10_000, "{inside} {outside}");
}

#[tokio::test]
async fn a_one_cell_wide_peak_keeps_its_value_on_the_square_grid() {
    let peak = |column: usize, row: usize| {
        if row == 301 || column == 150 {
            900.0
        } else {
            1.0
        }
    };
    let source = RasterSrc::new(
        BandedRaster::new(vec![cells(peak)]).unwrap(),
        0.0,
        0.0,
        Crs::wgs84(),
        ValueKind::Peak,
    );
    let stored = StoredCells {
        source: Arc::new(source),
        geotransform: TALL_TILE,
    };
    let (engine, node) = engine_over(Box::new(SquareGridSrc::new(stored).unwrap()));
    for level in [0, 2] {
        let chunk = pulled(&engine, node, engine.extent(node).unwrap(), level).await;
        let band = chunk.bands.bands()[0].to_raster().unwrap();
        let (width, rows) = (band.width(), band.data().chunks(band.width()));
        let full_rows = rows
            .filter(|row| row[..width - 4].iter().all(|&value| value == 900.0))
            .count();
        assert!(full_rows >= 1, "level {level} lost the peak's row");
    }
}

fn masked_cog(geotransform: &[f64; 6], opaque: impl Fn(usize, usize) -> bool) -> &'static [u8] {
    let valid: Vec<bool> = (0..COLUMNS * ROWS)
        .map(|index| opaque(index % COLUMNS, index / COLUMNS))
        .collect();
    let values = valid.iter().map(|&valid| if valid { 200 } else { 0 });
    let bands = [TypedBand::U8 {
        samples: SampleGrid::new(COLUMNS, ROWS, 1.0, values.collect()).unwrap(),
        nodata: None,
    }];
    let params = CogParams {
        nodata: None,
        format: SampleFormat::U8,
        mask: true,
        ..params(geotransform, 0)
    };
    let tiles = cog_tile_order(COLUMNS, ROWS, &params)
        .into_iter()
        .map(|tile| {
            Ok(EncodedTile {
                image: encoded_tile(
                    typed_tile_bytes(&bands, tile.col, tile.row, &params)?,
                    1,
                    &params,
                )?,
                mask: Some(encoded_mask_tile(
                    &valid, COLUMNS, tile.col, tile.row, &params,
                )?),
            })
        });
    let mut file = std::io::Cursor::new(Vec::new());
    write_cog_encoded_tiles(COLUMNS, ROWS, 1, &params, tiles, &mut file).unwrap();
    file.into_inner().leak()
}

#[tokio::test]
async fn masked_cells_stay_masked_and_out_of_their_neighbours() {
    let opaque = |column: usize, _: usize| !(100..200).contains(&column);
    let source = CogSrc::open_cells(masked_cog(&TALL_TILE, opaque), ValueKind::Continuous, None)
        .unwrap()
        .on_square_grid()
        .unwrap();
    let (engine, node) = engine_over(source);
    let request = WindowReq {
        bbox: engine.extent(node).unwrap(),
        resolution: engine.grid(node).base_resolution,
        time: None,
    };
    let chunk = engine
        .pull_as_stored(node, request)
        .await
        .unwrap()
        .into_raster()
        .unwrap();
    let band = chunk.bands.bands()[0].to_raster().unwrap();
    let mask = chunk
        .bands
        .mask()
        .expect("a masked chunk")
        .to_raster()
        .unwrap();
    let cells = pixel_centers(&chunk);
    for ((center, value), valid) in cells.into_iter().zip(band.data()).zip(mask.data()) {
        let Some((column, row)) = cell_holding(&TALL_TILE, center) else {
            continue;
        };
        let want = if opaque(column, row) { 255.0 } else { 0.0 };
        assert_eq!(*valid, want, "mask at {center:?}");
        // a masked 0 taken into the kernel pulls the cells beside it under 200
        assert!(*valid == 0.0 || *value == 200.0, "{center:?} is {value}");
    }
}

fn write_vrt(directory: &Path, geotransform: &[f64; 6]) -> std::path::PathBuf {
    let tile = [0.0, 1.0, 0.0, 0.0, 0.0, -1.0];
    std::fs::write(
        directory.join("cells.tif"),
        cog(&cells(class_at), &params(&tile, 0)),
    )
    .unwrap();
    let rectangle = format!("xOff=\"0\" yOff=\"0\" xSize=\"{COLUMNS}\" ySize=\"{ROWS}\"");
    let path = directory.join("cells.vrt");
    std::fs::write(
        &path,
        format!(
            "<VRTDataset rasterXSize=\"{COLUMNS}\" rasterYSize=\"{ROWS}\"><SRS>EPSG:4326</SRS>\
             <GeoTransform>{}</GeoTransform><VRTRasterBand dataType=\"Float64\" band=\"1\"><SimpleSource>\
             <SourceFilename relativeToVRT=\"1\">cells.tif</SourceFilename><SourceBand>1</SourceBand>\
             <SrcRect {rectangle} /><DstRect {rectangle} /></SimpleSource></VRTRasterBand></VRTDataset>",
            geotransform.map(|number| format!("{number:?}")).join(", ")
        ),
    )
    .unwrap();
    path
}

#[tokio::test]
async fn a_south_up_vrt_of_wide_cells_reads_north_up() {
    let directory = tempfile::tempdir().unwrap();
    let south_up = [7.0, 0.002, 0.0, 60.4, 0.0, 0.001];
    let path = write_vrt(directory.path(), &south_up);
    let stored = VrtSrc::open_cells(&path, ValueKind::Categorical).unwrap();
    assert_eq!(stored.geotransform, south_up);
    let (engine, node) = engine_over(stored.on_square_grid().unwrap());
    let chunk = pulled(&engine, node, engine.extent(node).unwrap(), 0).await;
    let band = chunk.bands.bands()[0].to_raster().unwrap();
    let mut compared = 0;
    for (center, value) in pixel_centers(&chunk).into_iter().zip(band.data()) {
        if let Some((column, row)) = cell_holding(&south_up, center) {
            assert_eq!(*value, class_at(column, row), "at {center:?}");
            compared += 1;
        }
    }
    assert!(compared > 100_000, "{compared} pixels compared");
}

#[test]
fn a_square_cog_is_served_as_it_is_stored() {
    let square = [7.0, 0.001, 0.0, 61.0, 0.0, -0.001];
    let file = cog(&plane_cells(&square), &params(&square, 0));
    assert_eq!(
        CogReader::open(file).unwrap().meta().unwrap().pixel_width,
        0.001
    );
    let stored: StoredRaster<CogSrc<&[u8]>> =
        CogSrc::open_cells(file, ValueKind::Continuous, None).unwrap();
    let source = stored.on_square_grid().unwrap();
    assert!(source.stored_cells().is_none());
    assert_eq!(source.grid().base_resolution, 0.001);
}
