use std::collections::BTreeMap;
use std::io::Cursor;
use std::path::Path;

use futures::future::BoxFuture;
use geoplumb::caps::{
    BandDtypes, BandKinds, CapsPattern, CapsSet, Constraint, Dtype, RasterPattern, ResRange,
    SetField, ValueKind,
};
use geoplumb::element::Source;
use geoplumb::elements::{
    NetcdfFile, NetcdfLayer, NetcdfSrc, ZarrLayer, ZarrSrc, ZarrStore, write_netcdf, write_zarr,
};
use geoplumb::export::{ExportGrid, GeoreferencedGrid};
use geoplumb::window::GridSpec;
use geoplumb::{Bbox, Chunk, Crs, Engine, Graph, NodeId, RasterBands, RasterChunk, WindowReq};
use terrano_core::{SampleGrid, TypedBand};

const COLUMNS: usize = 60;
// two strips and two rows of zarr chunks, the second one short
const ROWS: usize = 600;

fn utm_grid() -> ExportGrid {
    ExportGrid {
        origin_x: 400_000.0,
        origin_y: 5_200_000.0,
        pixel_size: 30.0,
        cols: COLUMNS,
        rows: ROWS,
    }
}

fn samples<T>(value: impl Fn(usize) -> T) -> SampleGrid<T> {
    let values = (0..COLUMNS * ROWS).map(value).collect();
    SampleGrid::new(COLUMNS, ROWS, utm_grid().pixel_size, values).unwrap()
}

fn u8_band() -> TypedBand {
    TypedBand::U8 {
        samples: samples(|index| (index * 7 % 256) as u8),
        nodata: Some(200),
    }
}

fn u16_band() -> TypedBand {
    TypedBand::U16 {
        samples: samples(|index| (index * 31 % 65_536) as u16),
        nodata: Some(40_000),
    }
}

fn i16_band(nodata: Option<i16>) -> TypedBand {
    TypedBand::I16 {
        samples: samples(|index| (index as i32 * 13 % 65_000 - 32_500) as i16),
        nodata,
    }
}

fn u32_band() -> TypedBand {
    TypedBand::U32 {
        samples: samples(|index| u32::MAX - 1 - index as u32),
        nodata: None,
    }
}

fn f32_band() -> TypedBand {
    TypedBand::F32(samples(|index| match index % 11 {
        0 => f32::NAN,
        _ => index as f32 * 0.1,
    }))
}

struct BandsSrc(RasterChunk);

impl Source for BandsSrc {
    fn identity(&self) -> String {
        "BandsSrc".into()
    }

    fn constraint(&self) -> Constraint {
        let dtypes = self.0.bands.bands().iter().map(Dtype::of).collect();
        Constraint::Produces(CapsSet::one(CapsPattern::Raster(RasterPattern {
            dtypes: SetField::one(BandDtypes::from_bands(dtypes)),
            bands: SetField::one(self.0.bands.band_count() as u16),
            crs: SetField::one(self.0.crs.clone()),
            resolution: ResRange::at_least(self.0.resolution),
            chunk_px: SetField::one(256),
            value_kinds: SetField::one(BandKinds::from(ValueKind::Continuous)),
            masked: SetField::one(false),
        })))
    }

    fn grid(&self) -> GridSpec {
        GridSpec {
            origin_x: self.0.bbox.min_x,
            origin_y: self.0.bbox.max_y,
            base_resolution: self.0.resolution,
            chunk_px: 256,
            chunk_px_halving_levels: 0,
        }
    }

    fn extent(&self) -> Option<Bbox> {
        Some(self.0.bbox)
    }

    fn read<'a>(&'a self, request: &'a WindowReq) -> BoxFuture<'a, geoplumb::Result<Chunk>> {
        Box::pin(async move { Ok(Chunk::Raster(self.0.crop_to(&request.bbox))) })
    }
}

fn engine_in(crs: Crs, bands: Vec<TypedBand>) -> (Engine, NodeId) {
    let mut graph = Graph::new();
    let node = graph.add_source(Box::new(BandsSrc(RasterChunk {
        bands: RasterBands::new(bands).unwrap(),
        bbox: utm_grid().bbox(),
        resolution: utm_grid().pixel_size,
        crs,
    })));
    (Engine::new(graph, 64 << 20).unwrap(), node)
}

fn utm_32n() -> Crs {
    Crs::from_epsg(32632).unwrap()
}

async fn whole_grid(source: &dyn Source) -> RasterChunk {
    let request = WindowReq {
        bbox: utm_grid().bbox(),
        resolution: utm_grid().pixel_size,
        time: None,
    };
    let chunk = source.read(&request).await.unwrap().into_raster().unwrap();
    assert_eq!(chunk.crs, utm_32n());
    chunk
}

fn assert_same_cells(read: &TypedBand, written: &TypedBand, what: &str) {
    let (read, written) = (read.to_raster().unwrap(), written.to_raster().unwrap());
    let differing = read
        .data()
        .iter()
        .zip(written.data())
        .filter(|(a, b)| a != b && !(a.is_nan() && b.is_nan()))
        .count();
    assert_eq!(read.data().len(), written.data().len(), "{what}");
    assert_eq!(differing, 0, "{what}");
}

async fn netcdf_of(crs: Crs, bands: Vec<TypedBand>) -> geoplumb::Result<Vec<u8>> {
    let (engine, node) = engine_in(crs, bands);
    let mut file = Cursor::new(Vec::new());
    write_netcdf(&engine, node, utm_grid(), None, &mut file).await?;
    Ok(file.into_inner())
}

fn netcdf_band(path: &Path, band: usize) -> NetcdfSrc {
    let layer = NetcdfLayer {
        variable: format!("Band{}", band + 1),
        select: BTreeMap::new(),
        crs: None,
        datetime: None,
        value_kind: ValueKind::Continuous,
    };
    NetcdfSrc::open(&NetcdfFile::Path(path.to_path_buf()), &layer).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_netcdf_file_keeps_every_cell_and_is_cdf_5_only_where_cdf_2_has_no_type() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bands.nc");
    let in_cdf2 = vec![u8_band(), u16_band(), i16_band(Some(-5)), f32_band()];
    let in_cdf5 = vec![u8_band(), u32_band()];
    for (version, bands) in [(2, in_cdf2), (5, in_cdf5)] {
        let bytes = netcdf_of(utm_32n(), bands.clone()).await.unwrap();
        assert_eq!(bytes[..4], [b'C', b'D', b'F', version]);
        std::fs::write(&path, bytes).unwrap();
        for (band, written) in bands.iter().enumerate() {
            let read = whole_grid(&netcdf_band(&path, band)).await;
            let what = format!("cdf-{version} band {band}");
            assert_same_cells(&read.bands.bands()[0], written, &what);
        }
    }
}

#[tokio::test]
async fn a_netcdf_file_is_refused_for_a_cell_readers_take_as_missing() {
    let with_default_fill = |nodata| TypedBand::I16 {
        samples: samples(|index| match index {
            35_999 => -32_767,
            _ => 1,
        }),
        nodata,
    };
    let error = netcdf_of(utm_32n(), vec![with_default_fill(None)])
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("a cell of -32767"), "{error}");
    netcdf_of(utm_32n(), vec![with_default_fill(Some(0))])
        .await
        .unwrap();
}

#[tokio::test]
async fn cf_outputs_refuse_rotated_cells_and_a_crs_cf_has_no_grid_mapping_for() {
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("refused.zarr");
    let swiss = Crs::from_epsg(2056).unwrap();
    let rotated = GeoreferencedGrid {
        grid: utm_grid(),
        geotransform: [400_000.0, 30.0, 5.0, 5_200_000.0, 5.0, -30.0],
    };
    let cases = [
        (swiss, utm_grid().into(), "CF has no grid mapping"),
        (utm_32n(), rotated, "rotated geotransform"),
    ];
    for (crs, grid, reason) in cases {
        let (engine, node) = engine_in(crs, vec![f32_band()]);
        let mut file = Cursor::new(Vec::new());
        let netcdf = write_netcdf(&engine, node, grid, None, &mut file).await;
        let zarr = write_zarr(&engine, node, grid, None, &store).await;
        for error in [netcdf, zarr].map(|written| written.unwrap_err().to_string()) {
            assert!(error.contains(reason), "{error}");
        }
        assert!(file.get_ref().is_empty() && !store.exists());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_zarr_store_keeps_every_cell_and_writes_no_chunk_of_nodata_alone() {
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("bands.zarr");
    let empty_first_chunk = TypedBand::I16 {
        samples: samples(|index| if index / COLUMNS < 512 { -5 } else { 9 }),
        nodata: Some(-5),
    };
    let bands = vec![u8_band(), u32_band(), f32_band(), empty_first_chunk];
    let (engine, node) = engine_in(utm_32n(), bands.clone());
    write_zarr(&engine, node, utm_grid(), None, &store)
        .await
        .unwrap();
    for (band, written) in bands.iter().enumerate() {
        let layer = ZarrLayer {
            array: format!("Band{}", band + 1),
            x_coordinate: None,
            y_coordinate: None,
            select: BTreeMap::new(),
            crs: None,
            datetime: None,
            value_kind: ValueKind::Continuous,
        };
        let source = ZarrSrc::open(&ZarrStore::Path(store.clone()), &layer).unwrap();
        let read = whole_grid(&source).await;
        let read = &read.bands.bands()[0];
        assert_eq!(Dtype::of(read), Dtype::of(written), "band {band}");
        assert_same_cells(read, written, &format!("band {band}"));
    }
    assert!(!store.join("Band4/c/0/0").exists());
    assert!(store.join("Band4/c/1/0").is_file());
}

#[cfg(feature = "jp2")]
#[tokio::test(flavor = "multi_thread")]
async fn a_jpeg_2000_file_keeps_every_cell_and_refuses_types_grok_cannot_hold() {
    use geoplumb::elements::{Jp2Src, write_jp2};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cells.jp2");
    for band in [u8_band(), u16_band(), i16_band(Some(-5))] {
        let (engine, node) = engine_in(utm_32n(), vec![band.clone(), band.clone()]);
        let aux_xml = write_jp2(&engine, node, utm_grid(), None, &path)
            .await
            .unwrap()
            .expect("the band has a nodata value");
        std::fs::write(dir.path().join("cells.jp2.aux.xml"), aux_xml).unwrap();
        let source = Jp2Src::open(&path, ValueKind::Continuous).unwrap();
        let read = whole_grid(&source).await;
        for read in read.bands.bands() {
            assert_eq!(Dtype::of(read), Dtype::of(&band));
            assert_same_cells(read, &band, band.format().name());
        }
    }
    for bands in [
        vec![f32_band()],
        vec![u32_band()],
        vec![u8_band(), u16_band()],
    ] {
        let (engine, node) = engine_in(utm_32n(), bands);
        let error = write_jp2(&engine, node, utm_grid(), None, &path)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("a jpeg 2000 file is written"), "{error}");
    }
}
