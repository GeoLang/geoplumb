use std::path::Path;

use geoplumb::caps::ValueKind;
use geoplumb::element::Source;
use geoplumb::elements::{VrtDataset, VrtSrc};
use geoplumb::{Bbox, Crs, WindowReq};
use terrano_core::{
    BandedRaster, GeoKeyDirectory, GeoTiffMetadata, Raster, SampleFormat, TypedBand,
    write_geotiff_bands,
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
