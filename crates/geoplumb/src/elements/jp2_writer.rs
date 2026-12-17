use std::ffi::{CStr, CString};
use std::path::Path;
use std::ptr;

use grokj2k_sys::{
    _GRK_COLOR_SPACE_GRK_CLRSPC_GRAY as GRK_CLRSPC_GRAY,
    _GRK_COLOR_SPACE_GRK_CLRSPC_SRGB as GRK_CLRSPC_SRGB, _GRK_PROG_ORDER_GRK_LRCP as GRK_LRCP,
    _GRK_SUPPORTED_FILE_FMT_GRK_FMT_JP2 as GRK_FMT_JP2, GRK_PROFILE_1, grk_asoc,
    grk_component_mapping_comp, grk_compress, grk_compress_init, grk_compress_set_default_params,
    grk_cparameters, grk_image, grk_image_comp, grk_image_meta_new, grk_image_meta_set_asocs,
    grk_image_meta_set_field, grk_image_new, grk_object_unref, grk_palette_data, grk_version,
};
use terrano_core::{
    CogParams, Compression, GeoKeyDirectory, Nodata, Raster, SampleFormat, TypedBand, write_cog,
};

use crate::caps::{Crs, Dtype};
use crate::elements::jp2::{file_stream, grok_failure, initialize_grok};
use crate::engine::Engine;
use crate::error::{Error, Result};
use crate::export::{
    ExportGrid, GeoreferencedGrid, OutputCells, PixelScale, pam_dataset_xml, pixel_scale,
};
use crate::graph::NodeId;
use crate::window::TimeInterval;

// JP2Grok's default BLOCKXSIZE and BLOCKYSIZE
const TILE_PX: usize = 1024;

struct OwnedImage(*mut grk_image);

impl Drop for OwnedImage {
    fn drop(&mut self) {
        unsafe { grk_object_unref(&mut (*self.0).obj) };
    }
}

struct PaletteBoxes {
    lut: Vec<i32>,
    mappings: [grk_component_mapping_comp; 3],
    signs: [bool; 3],
    precisions: [u8; 3],
}

impl PaletteBoxes {
    fn new(colours: &[[u16; 3]]) -> PaletteBoxes {
        PaletteBoxes {
            // Source::palette has tiff ColorMap entries, which run to 65535
            lut: colours
                .iter()
                .flatten()
                .map(|&channel| i32::from(channel / 257))
                .collect(),
            mappings: [0, 1, 2].map(|palette_column| grk_component_mapping_comp {
                component: 0,
                mapping_type: 1,
                palette_column,
            }),
            signs: [false; 3],
            precisions: [8; 3],
        }
    }

    fn grok_palette(&mut self) -> grk_palette_data {
        grk_palette_data {
            lut: self.lut.as_mut_ptr(),
            num_entries: (self.lut.len() / 3) as u16,
            component_mapping: self.mappings.as_mut_ptr(),
            num_channels: 3,
            channel_sign: self.signs.as_mut_ptr(),
            channel_prec: self.precisions.as_mut_ptr(),
        }
    }
}

fn geojp2_geotiff(
    geotransform: &[f64; 6],
    scale: &PixelScale,
    geo_keys: GeoKeyDirectory,
) -> Result<Vec<u8>> {
    let pixel = Raster::from_vec(1, 1, vec![0.0], 1.0, f64::NAN)?;
    let params = CogParams {
        tile_width: 1,
        tile_height: 1,
        overview_levels: 0,
        geo_keys,
        origin_x: geotransform[0],
        origin_y: geotransform[3],
        pixel_width: scale.width,
        pixel_height: scale.height,
        compression: Compression::None,
        striped: true,
        format: SampleFormat::U8,
        nodata: None,
        ..CogParams::default()
    };
    let mut geotiff = Vec::new();
    write_cog(&pixel, &params, &mut geotiff)?;
    Ok(geotiff)
}

fn gmljp2_instance(
    grid: &ExportGrid,
    geotransform: &[f64; 6],
    crs: &Crs,
) -> Result<Option<String>> {
    let Some(code) = crs.epsg() else {
        return Ok(None);
    };
    let [origin_x, column_step, _, origin_y, _, row_step] = *geotransform;
    let northing_first = crs.lists_northing_first()?;
    let pair = |x: f64, y: f64| match northing_first {
        true => format!("{y} {x}"),
        false => format!("{x} {y}"),
    };
    let lower = pair(origin_x, origin_y + grid.rows as f64 * row_step);
    let upper = pair(origin_x + grid.cols as f64 * column_step, origin_y);
    let origin = pair(origin_x + column_step * 0.5, origin_y + row_step * 0.5);
    let column_offset = pair(column_step, 0.0);
    let row_offset = pair(0.0, row_step);
    let (last_column, last_row) = (grid.cols - 1, grid.rows - 1);
    Ok(Some(format!(
        r#"<gml:FeatureCollection
   xmlns:gml="http://www.opengis.net/gml"
   xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"
   xsi:schemaLocation="http://www.opengis.net/gml http://schemas.opengis.net/gml/3.1.1/profiles/gmlJP2Profile/1.0.0/gmlJP2Profile.xsd">
  <gml:boundedBy>
    <gml:Envelope srsName="urn:ogc:def:crs:EPSG::{code}">
      <gml:lowerCorner>{lower}</gml:lowerCorner>
      <gml:upperCorner>{upper}</gml:upperCorner>
    </gml:Envelope>
  </gml:boundedBy>
  <gml:featureMember>
    <gml:FeatureCollection>
      <gml:featureMember>
        <gml:RectifiedGridCoverage dimension="2" gml:id="RGC0001">
          <gml:rectifiedGridDomain>
            <gml:RectifiedGrid dimension="2">
              <gml:limits>
                <gml:GridEnvelope>
                  <gml:low>0 0</gml:low>
                  <gml:high>{last_column} {last_row}</gml:high>
                </gml:GridEnvelope>
              </gml:limits>
              <gml:axisName>x</gml:axisName>
              <gml:axisName>y</gml:axisName>
              <gml:origin>
                <gml:Point gml:id="P0001" srsName="urn:ogc:def:crs:EPSG::{code}">
                  <gml:pos>{origin}</gml:pos>
                </gml:Point>
              </gml:origin>
              <gml:offsetVector srsName="urn:ogc:def:crs:EPSG::{code}">{column_offset}</gml:offsetVector>
              <gml:offsetVector srsName="urn:ogc:def:crs:EPSG::{code}">{row_offset}</gml:offsetVector>
            </gml:RectifiedGrid>
          </gml:rectifiedGridDomain>
          <gml:rangeSet>
            <gml:File>
              <gml:rangeParameters/>
              <gml:fileName>gmljp2://codestream/0</gml:fileName>
              <gml:fileStructure>Record Interleaved</gml:fileStructure>
            </gml:File>
          </gml:rangeSet>
        </gml:RectifiedGridCoverage>
      </gml:featureMember>
    </gml:FeatureCollection>
  </gml:featureMember>
</gml:FeatureCollection>
"#
    )))
}

fn set_boxes(image: &mut grk_image, geotiff: Option<&[u8]>, gml: Option<String>) -> Result<()> {
    let failed = |what: &str| Error::Write(grok_failure(what));
    image.meta = unsafe { grk_image_meta_new() };
    if image.meta.is_null() {
        return Err(failed("Grok cannot allocate the JP2 boxes"));
    }
    if let Some(geotiff) = geotiff
        && !unsafe {
            grk_image_meta_set_field(
                image.meta,
                c"geotiff".as_ptr(),
                geotiff.as_ptr(),
                geotiff.len(),
            )
        }
    {
        return Err(failed("Grok cannot set the GeoJP2 box"));
    }
    if let Some(mut gml) = gml {
        let boxes = [
            grk_asoc {
                level: 0,
                label: c"gml.data".as_ptr(),
                xml: ptr::null_mut(),
                xml_len: 0,
            },
            grk_asoc {
                level: 1,
                label: c"gml.root-instance".as_ptr(),
                xml: gml.as_mut_ptr(),
                xml_len: gml.len() as u32,
            },
        ];
        let set =
            unsafe { grk_image_meta_set_asocs(image.meta, boxes.as_ptr(), boxes.len() as u32) };
        if !set {
            return Err(failed("Grok cannot set the GMLJP2 box"));
        }
    }
    Ok(())
}

fn lossless_parameters(grid: &ExportGrid, bands: usize, has_gml: bool) -> grk_cparameters {
    let mut parameters: grk_cparameters = unsafe { std::mem::zeroed() };
    unsafe { grk_compress_set_default_params(&mut parameters) };
    let (tile_width, tile_height) = (grid.cols.min(TILE_PX), grid.rows.min(TILE_PX));
    let (longest, shortest) = (tile_width.max(tile_height), tile_width.min(tile_height));
    let mut resolutions = 1;
    // profile 1 takes a lowest resolution of 128 pixels or less
    while (longest >> (resolutions - 1)) > 128 && (shortest >> resolutions) > 0 {
        resolutions += 1;
    }
    let whole_image = tile_width == grid.cols && tile_height == grid.rows;
    let profile_1 =
        (whole_image || tile_width == tile_height) && (longest >> (resolutions - 1)) <= 128;
    parameters.numlayers = 1;
    parameters.layer_rate[0] = 0.0;
    parameters.allocation_by_rate_distortion = false;
    parameters.tile_size_on = true;
    parameters.t_width = tile_width as u32;
    parameters.t_height = tile_height as u32;
    parameters.irreversible = false;
    parameters.numresolution = resolutions as u8;
    parameters.prog_order = GRK_LRCP;
    parameters.mct = u8::from(bands == 3 || bands == 4);
    parameters.cblockw_init = 64;
    parameters.cblockh_init = 64;
    // JP2Grok's default PRECINCTS
    const PRECINCT_WIDTHS: [u32; 9] = [512, 256, 128, 64, 32, 16, 8, 4, 2];
    const USER_PRECINCTS: u8 = 1;
    parameters.csty |= USER_PRECINCTS;
    parameters.res_spec = PRECINCT_WIDTHS.len() as u32;
    for (index, width) in PRECINCT_WIDTHS.into_iter().enumerate() {
        parameters.prcw_init[index] = width;
        parameters.prch_init[index] = 512;
    }
    if profile_1 {
        parameters.rsiz = GRK_PROFILE_1 as u16;
    }
    parameters.cod_format = GRK_FMT_JP2;
    if has_gml {
        // reader requirements 4 and 5 are profile 1 and profile 2 codestreams, 67 is gmljp2
        let profile_requirement = if profile_1 { 4 } else { 5 };
        parameters.jpx_branding = true;
        parameters.write_rreq = true;
        parameters.num_rreq_standard_features = 2;
        parameters.rreq_standard_features[0] = profile_requirement;
        parameters.rreq_standard_features[1] = 67;
    }
    parameters
}

fn copy_rows(component: &grk_image_comp, first_row: usize, band: &TypedBand) -> Result<()> {
    let samples: Vec<i32> = match band {
        TypedBand::U8 { samples, .. } => samples.values().iter().map(|&v| v.into()).collect(),
        TypedBand::U16 { samples, .. } => samples.values().iter().map(|&v| v.into()).collect(),
        TypedBand::I16 { samples, .. } => samples.values().iter().map(|&v| v.into()).collect(),
        other => {
            return Err(Error::Write(format!(
                "a {} chunk in a jpeg 2000 output",
                other.format().name()
            )));
        }
    };
    let stride = component.stride as usize;
    let data = component.data.cast::<i32>();
    for (row, values) in samples.chunks_exact(band.width()).enumerate() {
        let start = (first_row + row) * stride;
        // grok allocated stride times h samples of 32 bits for the component
        unsafe { ptr::copy_nonoverlapping(values.as_ptr(), data.add(start), values.len()) };
    }
    Ok(())
}

pub async fn write_jp2(
    engine: &Engine,
    node: NodeId,
    georeferenced: impl Into<GeoreferencedGrid>,
    time: Option<TimeInterval>,
    path: &Path,
) -> Result<Option<String>> {
    let GeoreferencedGrid { grid, geotransform } = georeferenced.into();
    let cells = OutputCells::new(engine, node, grid, time)?;
    let scale = pixel_scale(&geotransform)?;
    let bands = usize::from(cells.caps.bands);
    let dtypes: Vec<Dtype> = (0..bands)
        .map(|band| cells.caps.dtypes.band(band))
        .collect();
    let format = dtypes[0].format();
    if dtypes.iter().any(|dtype| dtype.format() != format) {
        return Err(Error::Write(
            "the bands have different sample types, and a jpeg 2000 file is written with one"
                .into(),
        ));
    }
    let (bits, signed) = match format {
        SampleFormat::U8 => (8, false),
        SampleFormat::U16 => (16, false),
        SampleFormat::I16 => (16, true),
        _ => {
            return Err(Error::Write(format!(
                "a jpeg 2000 file is written from u8, u16 or i16 bands, not {}: Grok holds at most \
                 16 bits, and gdal reads a signed 8 bit component as unsigned",
                format.name()
            )));
        }
    };
    let palette = engine.palette(node);
    if palette.is_some_and(|colours| bands != 1 || colours.len() > 256) {
        return Err(Error::Write(
            "a jpeg 2000 palette has at most 256 colours and one band".into(),
        ));
    }
    let side = |pixels: usize| {
        u32::try_from(pixels)
            .map_err(|_| Error::Write(format!("{pixels} pixels is past a jpeg 2000 side")))
    };
    let (columns, rows) = (side(grid.cols)?, side(grid.rows)?);
    initialize_grok();
    let failed = |what: &str| Error::Write(grok_failure(what));
    let mut components: Vec<grk_image_comp> = dtypes
        .iter()
        .map(|_| {
            let mut component: grk_image_comp = unsafe { std::mem::zeroed() };
            component.dx = 1;
            component.dy = 1;
            component.w = columns;
            component.h = rows;
            component.prec = bits;
            component.sgnd = signed;
            component
        })
        .collect();
    let colour_space = match palette {
        Some(_) => GRK_CLRSPC_SRGB,
        None => GRK_CLRSPC_GRAY,
    };
    let image = unsafe {
        grk_image_new(
            cells.caps.bands,
            components.as_mut_ptr(),
            colour_space,
            true,
        )
    };
    if image.is_null() {
        return Err(failed("Grok cannot allocate the image"));
    }
    let image = OwnedImage(image);
    let header = unsafe { &mut *image.0 };
    (header.x0, header.y0, header.x1, header.y1) = (0, 0, columns, rows);
    let image_components = unsafe { std::slice::from_raw_parts(header.comps, bands) };
    for component in image_components {
        let samples = component.stride as usize * component.h as usize;
        // grok reads the samples between w and stride, which it allocates without clearing
        unsafe { ptr::write_bytes(component.data.cast::<i32>(), 0, samples) };
    }
    let geo_keys = cells.caps.crs.geo_keys()?;
    let has_geo_keys = geo_keys.is_some();
    let geotiff = geo_keys
        .map(|geo_keys| geojp2_geotiff(&geotransform, &scale, geo_keys))
        .transpose()?;
    let gml = gmljp2_instance(&grid, &geotransform, &cells.caps.crs)?;
    let mut parameters = lossless_parameters(&grid, bands, gml.is_some());
    set_boxes(header, geotiff.as_deref(), gml)?;
    cells
        .for_each_strip(|first_row, strip| {
            for (component, band) in image_components.iter().zip(strip.bands.bands()) {
                copy_rows(component, first_row, band)?;
            }
            Ok(())
        })
        .await?;
    let version = unsafe { CStr::from_ptr(grk_version()) }.to_string_lossy();
    // gdal reads the reversibility of a codestream from this comment
    let comment = CString::new(format!(
        "Created by Grok version {version}. LOSSLESS settings used"
    ))
    .expect("a version has no nul byte");
    parameters.num_comments = 1;
    parameters.comment[0] = comment.as_ptr().cast_mut();
    parameters.comment_len[0] = comment.as_bytes().len() as u16;
    let mut stream = file_stream(path).map_err(Error::Write)?;
    let mut palette_boxes = palette.map(PaletteBoxes::new);
    let mut grok_palette = palette_boxes.as_mut().map(PaletteBoxes::grok_palette);
    let meta = unsafe { &mut *header.meta };
    if let Some(grok_palette) = &mut grok_palette {
        meta.color.palette = grok_palette;
    }
    let codec = unsafe { grk_compress_init(&mut stream, &mut parameters, image.0) };
    let written = match codec.is_null() {
        true => 0,
        false => unsafe { grk_compress(codec, ptr::null_mut()) },
    };
    // grok frees a palette it finds in the image with delete, and rust allocated this one
    meta.color.palette = ptr::null_mut();
    if !codec.is_null() {
        unsafe { grk_object_unref(codec) };
    }
    if written == 0 {
        return Err(failed("Grok cannot write the jpeg 2000 file"));
    }
    let nodata: Vec<Option<Nodata>> = dtypes.iter().map(Dtype::declared_nodata).collect();
    // jpeg 2000 has no box for nodata, and gdal reads it from the .aux.xml
    let needs_aux_xml = !has_geo_keys || nodata.iter().any(Option::is_some);
    Ok(needs_aux_xml.then(|| pam_dataset_xml(&geotransform, &cells.caps.crs, nodata)))
}
