use std::path::Path;

use geoplumb::caps::ValueKind;
use geoplumb::element::Source;
use geoplumb::elements::{VrtDataset, VrtSrc};
use geoplumb::{Bbox, Crs, WindowReq};
use terrano_core::{
    BandedRaster, CogParams, EncodedTile, GeoKeyDirectory, GeoTiffMetadata, Raster, SampleFormat,
    SampleGrid, TypedBand, cog_tile_order, encoded_mask_tile, encoded_tile, typed_tile_bytes,
    write_cog_encoded_tiles, write_geotiff_bands,
};

fn write_u8_tiff(path: &Path, columns: usize, values: Vec<f64>) {
    let rows = values.len() / columns;
    let meta = GeoTiffMetadata {
        origin_x: 0.0,
        origin_y: 4.0,
        pixel_width: 1.0,
        pixel_height: 1.0,
        geo_keys: GeoKeyDirectory::geographic(4326),
    };
    let raster = Raster::from_vec(columns, rows, values, 1.0, f64::NAN).unwrap();
    let mut bytes = Vec::new();
    write_geotiff_bands(
        &BandedRaster::new(vec![raster]).unwrap(),
        &meta,
        SampleFormat::U8,
        &mut bytes,
    )
    .unwrap();
    std::fs::write(path, bytes).unwrap();
}

const VRT: &str = r#"<VRTDataset rasterXSize="6" rasterYSize="4">
  <SRS>EPSG:4326</SRS>
  <GeoTransform>0, 1, 0, 4, 0, -1</GeoTransform>
  <VRTRasterBand dataType="Byte" band="1">
    <NoDataValue>255</NoDataValue>
    <SimpleSource>
      <SourceFilename relativeToVRT="1">fine.tif</SourceFilename>
      <SourceBand>1</SourceBand>
      <SrcRect xOff="0" yOff="0" xSize="4" ySize="4" />
      <DstRect xOff="0" yOff="0" xSize="4" ySize="4" />
    </SimpleSource>
    <ComplexSource>
      <SourceFilename relativeToVRT="1">coarse.tif</SourceFilename>
      <SourceBand>1</SourceBand>
      <SrcRect xOff="0" yOff="0" xSize="2" ySize="2" />
      <DstRect xOff="2" yOff="0" xSize="4" ySize="4" />
      <NODATA>0</NODATA>
      <ScaleOffset>1</ScaleOffset>
      <ScaleRatio>2</ScaleRatio>
    </ComplexSource>
  </VRTRasterBand>
</VRTDataset>
"#;

fn fixture(directory: &Path) -> std::path::PathBuf {
    write_u8_tiff(
        &directory.join("fine.tif"),
        4,
        (10..26).map(f64::from).collect(),
    );
    write_u8_tiff(&directory.join("coarse.tif"), 2, vec![1.0, 0.0, 3.0, 4.0]);
    let path = directory.join("mosaic.vrt");
    std::fs::write(&path, VRT).unwrap();
    path
}

#[tokio::test]
async fn later_sources_cover_earlier_ones_except_where_their_nodata_masks_them() {
    let directory = tempfile::tempdir().unwrap();
    let source = VrtSrc::open(&fixture(directory.path()), ValueKind::Continuous).unwrap();
    assert_eq!(source.extent(), Some(Bbox::new(0.0, 0.0, 6.0, 4.0)));
    let request = WindowReq {
        bbox: Bbox::new(0.0, 0.0, 6.0, 4.0),
        resolution: 1.0,
        time: None,
    };
    let chunk = source.read(&request).await.unwrap().into_raster().unwrap();
    assert_eq!(chunk.crs, Crs::wgs84());
    let TypedBand::U8 { samples, nodata } = chunk.bands.band(0).unwrap() else {
        panic!("the vrt band is Byte");
    };
    assert_eq!(*nodata, Some(255));
    // coarse.tif doubled onto columns 2 to 5 as value * 2 + 1, its masked 0 showing the band's nodata
    #[rustfmt::skip]
    let expected = [
        10, 11, 3, 3, 255, 255,
        14, 15, 3, 3, 255, 255,
        18, 19, 7, 7, 9, 9,
        22, 23, 7, 7, 9, 9,
    ];
    assert_eq!(samples.values(), expected);
}

#[tokio::test]
async fn a_vrt_of_a_south_up_file_counts_rows_as_the_file_stores_them() {
    // south_up.tif was written by gdal with a positive row step, and south_up.vrt by gdal_translate -of VRT
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/vrt_fixture/south_up.vrt");
    let stored = VrtSrc::open_cells(&path, ValueKind::Categorical).unwrap();
    let source = stored.on_square_grid().unwrap();
    let request = WindowReq {
        bbox: Bbox::new(500_000.0, 5_000_000.0, 500_040.0, 5_000_030.0),
        resolution: 10.0,
        time: None,
    };
    let chunk = source.read(&request).await.unwrap().into_raster().unwrap();
    #[rustfmt::skip]
    let north_up = [
        9.0, 10.0, 11.0, 12.0,
        5.0, 6.0, 7.0, 8.0,
        1.0, 2.0, 3.0, 4.0,
    ];
    assert_eq!(
        chunk.bands.band(0).unwrap().to_raster().unwrap().data(),
        north_up
    );
}

#[test]
fn a_written_vrt_reads_back_as_the_same_dataset() {
    let directory = tempfile::tempdir().unwrap();
    let path = fixture(directory.path());
    let dataset = VrtDataset::read(&path).unwrap();
    let written = directory.path().join("written.vrt");
    std::fs::write(&written, dataset.to_xml(directory.path()).unwrap()).unwrap();
    assert_eq!(VrtDataset::read(&written).unwrap(), dataset);
}

fn one_file_vrt(band_nodata: &str, source_kind: &str, source_nodata: &str) -> String {
    format!(
        r#"<VRTDataset rasterXSize="8" rasterYSize="8">
  <SRS>EPSG:4326</SRS>
  <GeoTransform>0, 1, 0, 8, 0, -1</GeoTransform>
  <VRTRasterBand dataType="Byte" band="1">
    {band_nodata}
    <{source_kind}>
      <SourceFilename relativeToVRT="1">fine.tif</SourceFilename>
      <SourceBand>1</SourceBand>
      <SrcRect xOff="0" yOff="0" xSize="8" ySize="8" />
      <DstRect xOff="0" yOff="0" xSize="8" ySize="8" />
      {source_nodata}
    </{source_kind}>
  </VRTRasterBand>
</VRTDataset>
"#
    )
}

async fn values_at(path: &Path, resolution: f64) -> Vec<f64> {
    values_of_kind_at(path, ValueKind::Continuous, resolution).await
}

async fn values_of_kind_at(path: &Path, value_kind: ValueKind, resolution: f64) -> Vec<f64> {
    let source = VrtSrc::open(path, value_kind).unwrap();
    let request = WindowReq {
        bbox: source.extent().unwrap(),
        resolution,
        time: None,
    };
    let chunk = source.read(&request).await.unwrap().into_raster().unwrap();
    let band = chunk.bands.band(0).unwrap().to_raster().unwrap();
    band.data().to_vec()
}

#[tokio::test]
async fn a_coarse_pull_reads_the_overview_of_a_source_and_a_fine_one_its_full_resolution() {
    let directory = tempfile::tempdir().unwrap();
    write_u8_tiff(&directory.path().join("fine.tif"), 8, vec![10.0; 64]);
    // values the full-resolution cells do not average to
    let overview: Vec<f64> = (20..36).map(f64::from).collect();
    write_u8_tiff(&directory.path().join("fine.tif.ovr"), 4, overview.clone());
    let path = directory.path().join("one.vrt");
    std::fs::write(&path, one_file_vrt("", "SimpleSource", "")).unwrap();
    assert_eq!(values_at(&path, 1.0).await, [10.0; 64]);
    assert_eq!(values_at(&path, 2.0).await, overview);
    assert_eq!(values_at(&path, 4.0).await, [23.0, 25.0, 31.0, 33.0]);

    // fine.tif declares no nodata, so its overview may have averaged cells of 0 in
    for vrt in [
        one_file_vrt("", "ComplexSource", "<NODATA>0</NODATA>"),
        one_file_vrt("<NoDataValue>0</NoDataValue>", "SimpleSource", ""),
    ] {
        std::fs::write(&path, vrt).unwrap();
        assert_eq!(values_at(&path, 2.0).await, [10.0; 16]);
    }
}

#[tokio::test]
async fn class_codes_are_not_read_from_an_averaged_overview() {
    let directory = tempfile::tempdir().unwrap();
    let row = [10.0, 10.0, 10.0, 50.0, 50.0, 50.0, 50.0, 50.0];
    write_u8_tiff(&directory.path().join("fine.tif"), 8, row.repeat(8));
    let averages = [10.0, 30.0, 50.0, 50.0].repeat(4);
    write_u8_tiff(&directory.path().join("fine.tif.ovr"), 4, averages);
    let path = directory.path().join("one.vrt");
    std::fs::write(&path, one_file_vrt("", "SimpleSource", "")).unwrap();
    assert_eq!(
        values_of_kind_at(&path, ValueKind::Categorical, 2.0).await,
        [10.0, 10.0, 50.0, 50.0].repeat(4)
    );
    assert_eq!(
        values_of_kind_at(&path, ValueKind::Peak, 2.0).await,
        [10.0, 50.0, 50.0, 50.0].repeat(4)
    );
}

#[tokio::test]
async fn a_source_without_overviews_leaves_the_others_reading_theirs() {
    let directory = tempfile::tempdir().unwrap();
    let write = |name: &str, columns, value, cells| {
        write_u8_tiff(&directory.path().join(name), columns, vec![value; cells]);
    };
    write("fine.tif", 4, 10.0, 16);
    write("fine.tif.ovr", 2, 20.0, 4);
    write("coarse.tif", 2, 30.0, 4);
    let path = directory.path().join("mosaic.vrt");
    let without_band_nodata = VRT.replace("<NoDataValue>255</NoDataValue>", "");
    std::fs::write(&path, without_band_nodata).unwrap();
    let source = VrtSrc::open(&path, ValueKind::Continuous).unwrap();
    let request = WindowReq {
        bbox: Bbox::new(0.0, 0.0, 6.0, 4.0),
        resolution: 2.0,
        time: None,
    };
    let chunk = source.read(&request).await.unwrap().into_raster().unwrap();
    let band = chunk.bands.band(0).unwrap().to_raster().unwrap();
    assert_eq!(band.data(), [20.0, 61.0, 61.0, 20.0, 61.0, 61.0]);
}

#[tokio::test]
async fn an_overview_pixel_across_two_output_pixels_counts_in_both() {
    let directory = tempfile::tempdir().unwrap();
    write_u8_tiff(&directory.path().join("fine.tif"), 8, vec![90.0; 64]);
    let overview = [10.0, 20.0, 30.0, 40.0].repeat(4);
    write_u8_tiff(&directory.path().join("fine.tif.ovr"), 4, overview);
    let path = directory.path().join("shifted.vrt");
    let shifted = one_file_vrt("", "SimpleSource", "")
        .replace(r#"<DstRect xOff="0""#, r#"<DstRect xOff="1""#);
    std::fs::write(&path, shifted).unwrap();
    // the vrt is 0 in its first column, which the file does not reach
    assert_eq!(
        values_at(&path, 2.0).await,
        [5.0, 15.0, 25.0, 35.0].repeat(4)
    );
}

fn write_tiff_with_an_opaque_right_half(path: &Path) {
    let opaque = |index: usize| index % 8 >= 4;
    let valid: Vec<bool> = (0..64).map(opaque).collect();
    let values = valid.iter().map(|&valid| if valid { 50 } else { 7 });
    let bands = [TypedBand::U8 {
        samples: SampleGrid::new(8, 8, 1.0, values.collect()).unwrap(),
        nodata: None,
    }];
    let params = CogParams {
        tile_width: 16,
        tile_height: 16,
        overview_levels: 0,
        geo_keys: GeoKeyDirectory::geographic(4326),
        origin_x: 0.0,
        origin_y: 8.0,
        pixel_width: 1.0,
        pixel_height: 1.0,
        nodata: None,
        format: SampleFormat::U8,
        mask: true,
        ..CogParams::default()
    };
    let tiles = cog_tile_order(8, 8, &params).into_iter().map(|tile| {
        let image = typed_tile_bytes(&bands, tile.col, tile.row, &params)?;
        Ok(EncodedTile {
            image: encoded_tile(image, 1, &params)?,
            mask: Some(encoded_mask_tile(&valid, 8, tile.col, tile.row, &params)?),
        })
    });
    let mut file = std::io::Cursor::new(Vec::new());
    write_cog_encoded_tiles(8, 8, 1, &params, tiles, &mut file).unwrap();
    std::fs::write(path, file.into_inner()).unwrap();
}

#[tokio::test]
async fn masked_pixels_of_a_source_leave_the_earlier_source_visible() {
    let directory = tempfile::tempdir().unwrap();
    write_u8_tiff(&directory.path().join("fine.tif"), 8, vec![10.0; 64]);
    write_tiff_with_an_opaque_right_half(&directory.path().join("internal.tif"));
    let right_half = |opaque: f64, masked: f64| {
        let row = [
            masked, masked, masked, masked, opaque, opaque, opaque, opaque,
        ];
        row.repeat(8)
    };
    write_u8_tiff(
        &directory.path().join("sidecar.tif"),
        8,
        right_half(50.0, 7.0),
    );
    write_u8_tiff(
        &directory.path().join("sidecar.tif.msk"),
        8,
        right_half(255.0, 0.0),
    );
    let path = directory.path().join("two.vrt");
    let nodata = "<NoDataValue>255</NoDataValue>";
    for (band_nodata, masked_file) in [
        (nodata, "internal.tif"),
        ("", "internal.tif"),
        (nodata, "sidecar.tif"),
    ] {
        let one = one_file_vrt(band_nodata, "SimpleSource", "");
        let (start, end) = (
            one.find("<SimpleSource>").unwrap(),
            one.find("  </VRTRasterBand>").unwrap(),
        );
        let over = one[start..end].replace("fine.tif", masked_file);
        std::fs::write(&path, format!("{}{over}{}", &one[..end], &one[end..])).unwrap();
        assert_eq!(
            values_at(&path, 1.0).await,
            right_half(50.0, 10.0),
            "{masked_file} {band_nodata}"
        );
    }
}
