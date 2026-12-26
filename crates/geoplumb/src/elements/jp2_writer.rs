use std::path::Path;

use excalibur::decode::{Component, Image};
use excalibur::encode::{self, Options};
use excalibur::jp2::{Jp2, association_box, label_box, xml_box};
use terrano_core::{
    CogParams, Compression, GeoKeyDirectory, Nodata, Raster, SampleFormat, TypedBand, write_cog,
};

use crate::caps::{Crs, Dtype};
use crate::elements::jp2::{GEOJP2_UUID, on_rayon_threads};
use crate::engine::Engine;
use crate::error::{Error, Result};
use crate::export::{
    ExportGrid, GeoreferencedGrid, OutputCells, PixelScale, pam_dataset_xml, pixel_scale,
};
use crate::graph::NodeId;
use crate::window::TimeInterval;

// JP2OpenJPEG's default BLOCKXSIZE and BLOCKYSIZE
const TILE_PX: usize = 1024;
// Rsiz of ISO 15444-1 table A.10
const PROFILE_1: u16 = 2;
// EnumCS values of ISO 15444-1 table I.10
const SRGB: u32 = 16;
const GREYSCALE: u32 = 17;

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

fn boxed(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let length = (body.len() + 8) as u32;
    [&length.to_be_bytes(), kind.as_slice(), body].concat()
}

fn metadata_boxes(geotiff: Option<Vec<u8>>, gml: Option<&str>) -> Vec<u8> {
    let geojp2 = geotiff.map(|geotiff| boxed(b"uuid", &[&GEOJP2_UUID, &geotiff[..]].concat()));
    let gmljp2 = gml.map(|gml| {
        let instance = association_box(&[label_box("gml.root-instance"), xml_box(gml)]);
        association_box(&[label_box("gml.data"), instance])
    });
    [geojp2, gmljp2].into_iter().flatten().flatten().collect()
}

struct LosslessLayout {
    tile_size: (u32, u32),
    levels: u8,
    profile_1: bool,
}

fn lossless_layout(grid: &ExportGrid) -> LosslessLayout {
    let (tile_width, tile_height) = (grid.cols.min(TILE_PX), grid.rows.min(TILE_PX));
    let (longest, shortest) = (tile_width.max(tile_height), tile_width.min(tile_height));
    let mut levels = 0;
    // profile 1 takes a lowest resolution of 128 pixels or less
    while (longest >> levels) > 128 && (shortest >> (levels + 1)) > 0 {
        levels += 1;
    }
    let whole_image = tile_width == grid.cols && tile_height == grid.rows;
    LosslessLayout {
        tile_size: (tile_width as u32, tile_height as u32),
        levels,
        profile_1: (whole_image || tile_width == tile_height) && (longest >> levels) <= 128,
    }
}

fn with_gmljp2_requirement(file: Vec<u8>, profile_1: bool) -> Result<Vec<u8>> {
    let file_type = &Jp2::parse(&file)
        .map_err(|e| Error::Write(e.to_string()))?
        .boxes[1];
    let after_file_type = file_type.payload.end;
    // reader requirements 4 and 5 are profile 1 and profile 2 codestreams, 67 is gmljp2
    let profile_requirement = if profile_1 { 4 } else { 5 };
    let one_byte_masks = [1, 0b1100_0000, 0b1000_0000];
    let requirements = [
        0,
        2,
        0,
        profile_requirement,
        0b1000_0000,
        0,
        67,
        0b0100_0000,
    ];
    let no_vendor_requirements = [0, 0];
    Ok([
        &excalibur::jp2::SIGNATURE,
        &boxed(b"ftyp", b"jpx \0\0\0\0jp2 jpx ")[..],
        &boxed(
            b"rreq",
            &[&one_byte_masks[..], &requirements, &no_vendor_requirements].concat(),
        ),
        &file[after_file_type..],
    ]
    .concat())
}

fn encoded_jp2(
    image: &Image,
    layout: LosslessLayout,
    palette: Option<&[[u16; 3]]>,
    geotiff: Option<Vec<u8>>,
    gml: Option<&str>,
) -> Result<Vec<u8>> {
    let failed = |e: excalibur::Error| Error::Write(e.to_string());
    let bands = image.components.len();
    let profile_1 = layout.profile_1;
    let options = Options {
        reversible: true,
        tile_size: Some(layout.tile_size),
        levels: layout.levels,
        // JP2OpenJPEG's default PRECINCTS, 512 rows by 512 to 2 columns
        precincts: (1..=9).rev().map(|exponent| (exponent, 9)).collect(),
        mct: Some(bands == 3 || bands == 4),
        rsiz: if profile_1 { PROFILE_1 } else { 0 },
        colour_space: Some(match palette {
            Some(_) => SRGB,
            None => GREYSCALE,
        }),
        // Source::palette has tiff ColorMap entries, which run to 65535
        palette: palette.map(|colours| {
            let channel =
                |index: usize| colours.iter().map(|c| i32::from(c[index] / 257)).collect();
            ([0, 1, 2].map(channel).to_vec(), 8)
        }),
        boxes: metadata_boxes(geotiff, gml),
        ..Options::default()
    };
    let codestream = on_rayon_threads(|| encode::encode(image, &options)).map_err(failed)?;
    // excalibur writes the length of the codestream box in 32 bits and drops the bits above
    if codestream.len() > u32::MAX as usize - 8 {
        return Err(Error::Write(format!(
            "the jpeg 2000 codestream takes {} bytes, and its box holds at most 4 GiB",
            codestream.len()
        )));
    }
    let file = encode::wrap_jp2(image, &codestream, &options).map_err(failed)?;
    match gml {
        Some(_) => with_gmljp2_requirement(file, profile_1),
        None => Ok(file),
    }
}

fn append_rows(component: &mut Component, band: &TypedBand) -> Result<()> {
    let data = &mut component.data;
    match band {
        TypedBand::U8 { samples, .. } => {
            data.extend(samples.values().iter().map(|&v| i32::from(v)))
        }
        TypedBand::U16 { samples, .. } => {
            data.extend(samples.values().iter().map(|&v| i32::from(v)))
        }
        TypedBand::I16 { samples, .. } => {
            data.extend(samples.values().iter().map(|&v| i32::from(v)))
        }
        other => {
            return Err(Error::Write(format!(
                "a {} chunk in a jpeg 2000 output",
                other.format().name()
            )));
        }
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
                "a jpeg 2000 file is written from u8, u16 or i16 bands, not {}: the jp2 source reads at \
                 most 16 bits, and gdal reads a signed 8 bit component as unsigned",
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
    let mut image = Image {
        components: dtypes
            .iter()
            .map(|_| Component {
                width: columns,
                height: rows,
                precision: bits,
                signed,
                data: Vec::with_capacity(grid.cols * grid.rows),
            })
            .collect(),
    };
    let geo_keys = cells.caps.crs.geo_keys()?;
    let has_geo_keys = geo_keys.is_some();
    let geotiff = geo_keys
        .map(|geo_keys| geojp2_geotiff(&geotransform, &scale, geo_keys))
        .transpose()?;
    let gml = gmljp2_instance(&grid, &geotransform, &cells.caps.crs)?;
    cells
        .for_each_strip(|_first_row, strip| {
            for (component, band) in image.components.iter_mut().zip(strip.bands.bands()) {
                append_rows(component, band)?;
            }
            Ok(())
        })
        .await?;
    let file = encoded_jp2(
        &image,
        lossless_layout(&grid),
        palette,
        geotiff,
        gml.as_deref(),
    )?;
    std::fs::write(path, file).map_err(|e| Error::Write(format!("{}: {e}", path.display())))?;
    let nodata: Vec<Option<Nodata>> = dtypes.iter().map(Dtype::declared_nodata).collect();
    // jpeg 2000 has no box for nodata, and gdal reads it from the .aux.xml
    let needs_aux_xml = !has_geo_keys || nodata.iter().any(Option::is_some);
    Ok(needs_aux_xml.then(|| pam_dataset_xml(&geotransform, &cells.caps.crs, nodata)))
}
