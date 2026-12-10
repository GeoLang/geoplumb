use std::path::{Path, PathBuf};

use geoplumb::caps::{Dtype, ValueKind};
use geoplumb::element::Source;
use geoplumb::elements::{RasterFile, RasterFileFormat, RasterFileSrc};
use geoplumb::{Bbox, Crs, WindowReq};
use terrano_core::TypedBand;

const WGS84_WKT: &str = r#"GEOGCS["WGS 84",DATUM["WGS_1984",SPHEROID["WGS 84",6378137,298.257223563,AUTHORITY["EPSG","7030"]],AUTHORITY["EPSG","6326"]],PRIMEM["Greenwich",0],UNIT["degree",0.0174532925199433],AUTHORITY["EPSG","4326"]]"#;

fn write(dir: &tempfile::TempDir, name: &str, bytes: impl AsRef<[u8]>) -> PathBuf {
    let path = dir.path().join(name);
    std::fs::write(&path, bytes).unwrap();
    path
}

fn read(path: &Path, format: RasterFileFormat) -> RasterFile {
    assert_eq!(RasterFileFormat::detect(path).unwrap(), Some(format));
    RasterFile::read(path, format).unwrap()
}

fn values(band: &TypedBand) -> Vec<f64> {
    band.to_raster().data().to_vec()
}

fn assert_values(band: &TypedBand, expected: &[f64]) {
    let actual = values(band);
    assert_eq!(actual.len(), expected.len());
    for (at, (actual, expected)) in actual.iter().zip(expected).enumerate() {
        assert!(
            (actual.is_nan() && expected.is_nan()) || actual == expected,
            "cell {at}: read {actual}, expected {expected}"
        );
    }
}

fn assert_grid(file: &RasterFile, origin: (f64, f64), cell_size: f64) {
    assert_eq!((file.origin_x, file.origin_y), origin);
    assert_eq!(file.cell_size, cell_size);
}

fn epsg(file: &RasterFile) -> Option<u32> {
    file.crs.as_ref().and_then(Crs::epsg)
}

#[test]
fn aaigrid_reads_an_integer_grid_with_nodata_and_its_prj() {
    let dir = tempfile::tempdir().unwrap();
    let path = write(
        &dir,
        "grid.asc",
        "ncols 3\nnrows 2\nxllcorner 10.0\nyllcorner 50.0\ncellsize 0.5\nNODATA_value -9999\n1 2 3\n4 -9999 6\n",
    );
    write(&dir, "grid.prj", WGS84_WKT);
    let file = read(&path, RasterFileFormat::Aaigrid);
    assert_eq!(
        Dtype::of(&file.bands[0]),
        Dtype::I32 {
            nodata: Some(-9999)
        }
    );
    assert_eq!(file.nodata, vec![Some(-9999.0)]);
    assert_values(&file.bands[0], &[1.0, 2.0, 3.0, 4.0, f64::NAN, 6.0]);
    assert_grid(&file, (10.0, 51.0), 0.5);
    assert_eq!(epsg(&file), Some(4326));
}

#[test]
fn aaigrid_reads_float32_when_a_value_has_a_decimal_point_and_centres_from_xllcenter() {
    let dir = tempfile::tempdir().unwrap();
    let path = write(
        &dir,
        "grid.asc",
        "NCOLS 2\nNROWS 2\nXLLCENTER 10.25\nYLLCENTER 50.25\nCELLSIZE 0.5\n1 2.5\n3 4\n",
    );
    let file = read(&path, RasterFileFormat::Aaigrid);
    assert_eq!(Dtype::of(&file.bands[0]), Dtype::F32);
    assert_values(&file.bands[0], &[1.0, 2.5, 3.0, 4.0]);
    assert_grid(&file, (10.0, 51.0), 0.5);
    assert!(file.crs.is_none());
}

#[test]
fn aaigrid_refuses_cells_that_are_not_square() {
    let dir = tempfile::tempdir().unwrap();
    let path = write(
        &dir,
        "grid.asc",
        "ncols 1\nnrows 1\nxllcorner 0.0\nyllcorner 0.0\ndx 1.0\ndy 2.0\n5\n",
    );
    let error = RasterFile::read(&path, RasterFileFormat::Aaigrid)
        .err()
        .unwrap()
        .to_string();
    assert!(error.contains("square cells"), "{error}");
}

#[test]
fn xyz_reads_a_complete_grid_listed_row_by_row_as_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let path = write(
        &dir,
        "grid.xyz",
        "X Y Z\n10.25 50.75 1\n10.75 50.75 2\n11.25 50.75 3\n10.25 50.25 4\n10.75 50.25 5\n11.25 50.25 6\n",
    );
    let file = read(&path, RasterFileFormat::Xyz);
    assert_eq!(Dtype::of(&file.bands[0]), Dtype::U8 { nodata: None });
    assert_values(&file.bands[0], &[1.0, 2.0, 3.0, 4.0, 5.0, 6.0]);
    assert_grid(&file, (10.0, 51.0), 0.5);
    assert!(file.crs.is_none());
}

#[test]
fn xyz_fills_missing_points_with_gdals_nodata_and_serves_rows_north_up() {
    let dir = tempfile::tempdir().unwrap();
    let path = write(
        &dir,
        "gaps.xyz",
        "10.25,50.25,4\n10.75,50.25,-5\n11.25,50.25,300\n10.25,50.75,1\n11.25,50.75,3\n",
    );
    let file = read(&path, RasterFileFormat::Xyz);
    assert_eq!(
        Dtype::of(&file.bands[0]),
        Dtype::I16 {
            nodata: Some(-32768)
        }
    );
    assert_eq!(file.nodata, vec![Some(-32768.0)]);
    assert_values(&file.bands[0], &[1.0, f64::NAN, 3.0, 4.0, -5.0, 300.0]);
    assert_grid(&file, (10.0, 51.0), 0.5);
}

#[test]
fn xyz_reads_a_grid_listed_column_by_column_as_gdal_rounds_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = write(
        &dir,
        "columns.xyz",
        "10.25 50.75 -2\n10.25 50.25 7\n10.75 50.75 1\n10.75 50.25 8\n",
    );
    let file = read(&path, RasterFileFormat::Xyz);
    assert_eq!(Dtype::of(&file.bands[0]), Dtype::I16 { nodata: None });
    assert_values(&file.bands[0], &[-1.0, 1.0, 7.0, 8.0]);
    assert_grid(&file, (10.0, 51.0), 0.5);
}

#[test]
fn envi_reads_big_endian_line_interleaved_bands_and_the_map_info_datum() {
    let dir = tempfile::tempdir().unwrap();
    let bands: [[i16; 6]; 2] = [[1, 2, 3, 4, 5, -1], [10, 20, 30, 40, 50, 60]];
    let mut data = Vec::new();
    for line in 0..2 {
        for band in &bands {
            for value in &band[line * 3..line * 3 + 3] {
                data.extend_from_slice(&value.to_be_bytes());
            }
        }
    }
    let path = write(&dir, "scene.bil", data);
    write(
        &dir,
        "scene.hdr",
        "ENVI\nsamples = 3\nlines   = 2\nbands = 2\nheader offset = 0\ndata type = 2\ninterleave = bil\nbyte order = 1\ndata ignore value = -1\nmap info = {Geographic Lat/Lon, 1, 1, 10.0, 51.0,\n 0.5, 0.5, WGS-84}\n",
    );
    let file = read(&path, RasterFileFormat::Envi);
    assert_eq!(file.bands.len(), 2);
    assert_eq!(Dtype::of(&file.bands[0]), Dtype::I16 { nodata: Some(-1) });
    assert_values(&file.bands[0], &[1.0, 2.0, 3.0, 4.0, 5.0, f64::NAN]);
    assert_values(&file.bands[1], &[10.0, 20.0, 30.0, 40.0, 50.0, 60.0]);
    assert_grid(&file, (10.0, 51.0), 0.5);
    assert_eq!(epsg(&file), Some(4326));
}

#[test]
fn envi_reads_pixel_interleaved_float32_past_a_header_offset_with_its_coordinate_system_string() {
    let dir = tempfile::tempdir().unwrap();
    let bands: [[f32; 4]; 2] = [[0.5, 1.5, 2.5, 3.5], [-0.25, -1.25, -2.25, -3.25]];
    let mut data = vec![0u8; 4];
    for cell in 0..4 {
        for band in &bands {
            data.extend_from_slice(&band[cell].to_le_bytes());
        }
    }
    let path = write(&dir, "scene.dat", data);
    write(
        &dir,
        "scene.dat.hdr",
        format!(
            "ENVI\nsamples = 2\nlines = 2\nbands = 2\nheader offset = 4\ndata type = 4\ninterleave = bip\nbyte order = 0\nmap info = {{Geographic Lat/Lon, 2, 2, 10.5, 50.5, 0.5, 0.5, WGS-84, units=Degrees}}\ncoordinate system string = {{{WGS84_WKT}}}\n"
        ),
    );
    let file = read(&path, RasterFileFormat::Envi);
    assert_eq!(Dtype::of(&file.bands[0]), Dtype::F32);
    assert_values(&file.bands[0], &[0.5, 1.5, 2.5, 3.5]);
    assert_values(&file.bands[1], &[-0.25, -1.25, -2.25, -3.25]);
    assert_grid(&file, (10.0, 51.0), 0.5);
    assert_eq!(epsg(&file), Some(4326));
}

struct Node {
    name: &'static str,
    type_name: &'static str,
    data: Vec<u8>,
    children: Vec<Node>,
}

fn flatten<'a>(node: &'a Node, nodes: &mut Vec<&'a Node>) {
    nodes.push(node);
    for child in &node.children {
        flatten(child, nodes);
    }
}

fn padded(text: &str, length: usize) -> Vec<u8> {
    let mut bytes = text.as_bytes().to_vec();
    bytes.resize(length, 0);
    bytes
}

// the header and Ehfa_File record take 38 bytes, then the blocks, the dictionary, the entries and their data
fn hfa_bytes(root: &Node, dictionary: &str, blocks: &[u8]) -> Vec<u8> {
    let mut nodes = Vec::new();
    flatten(root, &mut nodes);
    let index_of = |node: &Node| nodes.iter().position(|n| std::ptr::eq(*n, node)).unwrap();
    let dictionary_position = 38 + blocks.len();
    let records_start = dictionary_position + dictionary.len() + 1;
    let position = |index: usize| (records_start + 120 * index) as u32;
    let mut next = vec![0u32; nodes.len()];
    for node in &nodes {
        for pair in node.children.windows(2) {
            next[index_of(&pair[0])] = position(index_of(&pair[1]));
        }
    }
    let mut data_position = records_start + 120 * nodes.len();
    let mut records = Vec::new();
    let mut data = Vec::new();
    for (index, node) in nodes.iter().enumerate() {
        let child = node
            .children
            .first()
            .map_or(0, |child| position(index_of(child)));
        for word in [
            next[index],
            0,
            0,
            child,
            data_position as u32,
            node.data.len() as u32,
        ] {
            records.extend_from_slice(&word.to_le_bytes());
        }
        records.extend(padded(node.name, 64));
        records.extend(padded(node.type_name, 32));
        data.extend_from_slice(&node.data);
        data_position += node.data.len();
    }
    let mut bytes = padded("EHFA_HEADER_TAG", 16);
    bytes.extend_from_slice(&20u32.to_le_bytes());
    bytes.extend_from_slice(&1i32.to_le_bytes());
    bytes.extend_from_slice(&0u32.to_le_bytes());
    bytes.extend_from_slice(&position(0).to_le_bytes());
    bytes.extend_from_slice(&128i16.to_le_bytes());
    bytes.extend_from_slice(&(dictionary_position as u32).to_le_bytes());
    bytes.extend_from_slice(blocks);
    bytes.extend(padded(dictionary, dictionary.len() + 1));
    bytes.extend(records);
    bytes.extend(data);
    bytes
}

// the definitions gdal's HFACreate writes for these types
const HFA_DICTIONARY: &str = "{1:lwidth,1:lheight,1:e3:thematic,athematic,fft of real-valued data,layerType,1:e13:u1,u2,u4,u8,s8,u16,s16,u32,s32,f32,f64,c64,c128,pixelType,1:lblockWidth,1:lblockHeight,}Eimg_Layer,{1:sfileCode,1:Loffset,1:lsize,1:e2:false,true,logvalid,1:e2:no compression,ESRI GRID compression,compressionType,}Edms_VirtualBlockInfo,{1:lmin,1:lmax,}Edms_FreeIDList,{1:lnumvirtualblocks,1:lnumobjectsperblock,1:lnextobjectnum,1:e2:no compression,RLC compression,compressionType,0:poEdms_VirtualBlockInfo,blockinfo,0:poEdms_FreeIDList,freelist,1:tmodTime,}Edms_State,.";

fn words(values: &[u32]) -> Vec<u8> {
    values
        .iter()
        .flat_map(|value| value.to_le_bytes())
        .collect()
}

fn pointer_text(text: &str) -> Vec<u8> {
    let mut bytes = words(&[text.len() as u32 + 1, 0]);
    bytes.extend(padded(text, text.len() + 1));
    bytes
}

fn pointer_pair(first: f64, second: f64) -> Vec<u8> {
    let mut bytes = words(&[1, 0]);
    bytes.extend(first.to_le_bytes());
    bytes.extend(second.to_le_bytes());
    bytes
}

fn hfa_layer(pixel_type: u16, blocks: &[(u32, u32, u16)]) -> Node {
    let mut layer = words(&[3, 2]);
    layer.extend(1u16.to_le_bytes());
    layer.extend(pixel_type.to_le_bytes());
    layer.extend(words(&[2, 2]));

    let mut directory = words(&[blocks.len() as u32, 4, 0]);
    directory.extend(0u16.to_le_bytes());
    directory.extend(words(&[blocks.len() as u32, 0]));
    for &(offset, size, compression) in blocks {
        directory.extend(0i16.to_le_bytes());
        directory.extend(words(&[offset, size]));
        directory.extend(1u16.to_le_bytes());
        directory.extend(compression.to_le_bytes());
    }
    directory.extend(words(&[0, 0, 0]));

    let mut map_info = pointer_text("Geographic (Lat/Lon)");
    map_info.extend(pointer_pair(10.25, 50.75));
    map_info.extend(pointer_pair(11.25, 50.25));
    map_info.extend(pointer_pair(0.5, 0.5));
    map_info.extend(pointer_text("degrees"));

    let mut nodata = words(&[1, 0, 1, 1]);
    nodata.extend(10i16.to_le_bytes());
    nodata.extend(0i16.to_le_bytes());
    nodata.extend(9.0f64.to_le_bytes());

    let mut projection = b"PE_COORDSYS,.".to_vec();
    projection.resize(30, 0);
    projection.extend(padded(WGS84_WKT, WGS84_WKT.len() + 1));

    let child = |name, type_name, data| Node {
        name,
        type_name,
        data,
        children: Vec::new(),
    };
    Node {
        name: "Layer_1",
        type_name: "Eimg_Layer",
        data: layer,
        children: vec![
            child("RasterDMS", "Edms_State", directory),
            child("Map_Info", "Eprj_MapInfo", map_info),
            child(
                "Eimg_NonInitializedValue",
                "Eimg_NonInitializedValue",
                nodata,
            ),
            child("ProjectionX", "Eprj_MapProjection842", projection),
        ],
    }
}

fn hfa_file(pixel_type: u16) -> Vec<u8> {
    let raw: Vec<u8> = [1u16, 2, 4, 5]
        .iter()
        .flat_map(|value| value.to_le_bytes())
        .collect();
    // a minimum of 3, three runs whose counts start at byte 13 and whose 8-bit values start at byte 16
    let mut run_length = words(&[3, 3, 16]);
    run_length.extend([8, 1, 1, 2, 0, 4, 6]);
    let blocks_start = 38;
    let blocks = [
        (blocks_start, raw.len() as u32, 0),
        (blocks_start + raw.len() as u32, run_length.len() as u32, 1),
    ];
    let root = Node {
        name: "root",
        type_name: "root",
        data: Vec::new(),
        children: vec![hfa_layer(pixel_type, &blocks)],
    };
    hfa_bytes(&root, HFA_DICTIONARY, &[raw, run_length].concat())
}

#[test]
fn hfa_reads_raw_and_run_length_blocks_cropped_to_the_image() {
    let dir = tempfile::tempdir().unwrap();
    let path = write(&dir, "image.img", hfa_file(5));
    let file = read(&path, RasterFileFormat::Hfa);
    assert_eq!(Dtype::of(&file.bands[0]), Dtype::U16 { nodata: Some(9) });
    assert_eq!(file.nodata, vec![Some(9.0)]);
    assert_values(&file.bands[0], &[1.0, 2.0, 3.0, 4.0, 5.0, f64::NAN]);
    assert_grid(&file, (10.0, 51.0), 0.5);
    assert_eq!(epsg(&file), Some(4326));
}

#[test]
fn hfa_refuses_one_bit_layers_naming_them() {
    let dir = tempfile::tempdir().unwrap();
    let path = write(&dir, "image.img", hfa_file(0));
    let error = RasterFile::read(&path, RasterFileFormat::Hfa)
        .err()
        .unwrap()
        .to_string();
    assert!(error.contains("1-bit"), "{error}");
}

#[tokio::test]
async fn raster_file_source_serves_the_file_in_its_own_sample_format() {
    let dir = tempfile::tempdir().unwrap();
    let path = write(
        &dir,
        "grid.asc",
        "ncols 3\nnrows 2\nxllcorner 10.0\nyllcorner 50.0\ncellsize 0.5\nNODATA_value -9999\n1 2 3\n4 -9999 6\n",
    );
    let src = RasterFileSrc::open(
        &path,
        RasterFileFormat::Aaigrid,
        Some(Crs::wgs84()),
        ValueKind::Continuous,
    )
    .unwrap();
    assert_eq!(src.extent(), Some(Bbox::new(10.0, 50.0, 11.5, 51.0)));
    let req = WindowReq {
        bbox: Bbox::new(10.0, 50.0, 11.5, 51.0),
        resolution: 0.5,
        time: None,
    };
    let chunk = src.read(&req).await.unwrap().into_raster().unwrap();
    let band = &chunk.bands.bands()[0];
    assert_eq!(
        Dtype::of(band),
        Dtype::I32 {
            nodata: Some(-9999)
        }
    );
    assert_values(band, &[1.0, 2.0, 3.0, 4.0, f64::NAN, 6.0]);
}

#[test]
fn raster_file_source_asks_for_a_crs_the_file_lacks() {
    let dir = tempfile::tempdir().unwrap();
    let path = write(
        &dir,
        "grid.xyz",
        "10.25 50.75 1\n10.75 50.75 2\n10.25 50.25 3\n10.75 50.25 4\n",
    );
    let error = RasterFileSrc::open(&path, RasterFileFormat::Xyz, None, ValueKind::Continuous)
        .err()
        .unwrap()
        .to_string();
    assert!(error.contains("name one with crs"), "{error}");
}
