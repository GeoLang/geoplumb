use terrano_core::{Nodata, SampleFormat, TypedBand};

use crate::bands::{RasterBands, saturated, with_nodata};
use crate::caps::{
    BandDtypes, BandKinds, CapsPattern, CapsSet, Constraint, Dtype, FieldMask, RasterCaps,
    RasterPattern, SetField, gdal_type_name,
};
use crate::chunk::{Chunk, RasterChunk};
use crate::element::Transform;
use crate::elements::vrt::nodata_number;
use crate::error::{Error, Result};
use crate::window::WindowReq;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LinearScale {
    pub multiply: f64,
    pub add: f64,
}

impl LinearScale {
    pub fn between(
        source: (f64, f64),
        destination: Option<(f64, f64)>,
        output: SampleFormat,
    ) -> Result<LinearScale> {
        let (source_min, mut source_max) = source;
        // gdal_translate widens an empty source range by 0.1 to avoid a division by zero
        if source_max == source_min {
            source_max += 0.1;
        }
        if source_max == source_min {
            return Err(Error::InvalidGraph(format!(
                "scale source range {source_min} to {source_max} is empty"
            )));
        }
        // gdal_translate scales onto the integer type's range, or 0 to 1 for floats
        let integer_range = output
            .integer_range()
            .map(|range| (*range.start() as f64, *range.end() as f64));
        let (destination_min, destination_max) =
            destination.or(integer_range).unwrap_or((0.0, 1.0));
        let multiply = (destination_max - destination_min) / (source_max - source_min);
        Ok(LinearScale {
            multiply,
            add: destination_min - source_min * multiply,
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum OutputNodata {
    Source,
    Value(String),
    Unset,
}

pub struct TranslateOptions {
    pub bands: Vec<usize>,
    pub format: Option<SampleFormat>,
    pub scales: Option<Vec<LinearScale>>,
    pub nodata: OutputNodata,
}

#[derive(Debug)]
pub(crate) struct BandTranslation {
    pub(crate) source: usize,
    pub(crate) scale: Option<LinearScale>,
    pub(crate) output: Dtype,
}

pub struct Translate {
    input: RasterCaps,
    bands: Vec<BandTranslation>,
    band_count: u16,
}

fn output_nodata(source: Dtype, format: SampleFormat, nodata: &OutputNodata) -> Result<Dtype> {
    let label = match nodata {
        OutputNodata::Unset => None,
        OutputNodata::Value(_) if format.is_float() => {
            return Err(Error::InvalidGraph(format!(
                "a {} band marks absent cells with NaN and takes no nodata",
                format.name()
            )));
        }
        OutputNodata::Value(text) => {
            Some(nodata_number(text, "nodata", format).map_err(Error::InvalidGraph)?)
        }
        // gdal_translate drops a source nodata the output type cannot hold
        OutputNodata::Source => source
            .declared_nodata()
            .filter(|&value| Dtype::from_format(format, Some(value)).is_ok()),
    };
    Dtype::from_format(format, label)
}

impl Translate {
    pub fn new(input: &RasterCaps, options: TranslateOptions) -> Result<Translate> {
        let band_count = u16::try_from(options.bands.len())
            .map_err(|_| Error::InvalidGraph("translate selects more than 65535 bands".into()))?;
        if band_count == 0 {
            return Err(Error::InvalidGraph("translate selects no band".into()));
        }
        if let Some(&band) = options
            .bands
            .iter()
            .find(|&&band| band >= usize::from(input.bands))
        {
            return Err(Error::InvalidGraph(format!(
                "band {} is past the {} bands of the input",
                band + 1,
                input.bands
            )));
        }
        let scales: Vec<Option<LinearScale>> = match options.scales {
            Some(scales) if scales.len() != options.bands.len() => {
                return Err(Error::InvalidGraph(format!(
                    "{} scales for {} bands",
                    scales.len(),
                    options.bands.len()
                )));
            }
            Some(scales) => scales.into_iter().map(Some).collect(),
            None => vec![None; options.bands.len()],
        };
        let bands = options
            .bands
            .iter()
            .zip(scales)
            .map(|(&source, scale)| {
                let from = input.dtypes.band(source);
                let format = options.format.unwrap_or(from.format());
                let copy_only = !(from.fits_f64() && format.fits_f64());
                if copy_only && (format != from.format() || scale.is_some()) {
                    return Err(Error::InvalidGraph(format!(
                        "band {} is {}, and an {} band is only copied, not scaled or converted",
                        source + 1,
                        gdal_type_name(from.format()),
                        gdal_type_name(if from.fits_f64() {
                            format
                        } else {
                            from.format()
                        })
                    )));
                }
                Ok(BandTranslation {
                    source,
                    scale,
                    output: output_nodata(from, format, &options.nodata)?,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Translate {
            input: input.clone(),
            bands,
            band_count,
        })
    }
}

#[derive(Clone, Copy)]
enum Precision {
    Single,
    Double,
}

impl Precision {
    fn stored(self, value: f64) -> f64 {
        match self {
            Precision::Single => f64::from(value as f32),
            Precision::Double => value,
        }
    }

    fn rounded_half_away(self, value: f64) -> f64 {
        // GDALCopyWord adds or subtracts 0.5 in its input's float type and the cast truncates
        match self {
            Precision::Single => {
                let single = value as f32;
                f64::from(if single > 0.0 {
                    single + 0.5
                } else {
                    single - 0.5
                })
            }
            Precision::Double if value > 0.0 => value + 0.5,
            Precision::Double => value - 0.5,
        }
    }
}

fn is_integer(format: SampleFormat) -> bool {
    format.integer_range().is_some()
}

pub(crate) fn translated_band(
    band: &TypedBand,
    translation: &BandTranslation,
) -> Result<TypedBand> {
    if !band.format().fits_f64() {
        return Ok(with_nodata(band, translation.output.declared_nodata()));
    }
    let source = Dtype::of(band).format();
    let output = translation.output.format();
    let raster = band.to_raster()?;
    let precision = match translation.scale {
        // the vrt complex source gdal_translate scales through computes in float64 only for these types
        Some(_)
            if matches!(
                output,
                SampleFormat::I32 | SampleFormat::U32 | SampleFormat::F64
            ) || matches!(source, SampleFormat::I32 | SampleFormat::U32) =>
        {
            Precision::Double
        }
        Some(_) => Precision::Single,
        None if source == SampleFormat::F32 => Precision::Single,
        None => Precision::Double,
    };
    // gdal_translate leaves absent cells it scales at the output nodata, or zero without one
    let scaled_absent = match translation.output.declared_nodata().and_then(Nodata::f64) {
        Some(nodata) => nodata,
        None if is_integer(output) => 0.0,
        None => f64::NAN,
    };
    let sentinel = band.declared_nodata().and_then(Nodata::f64);
    let values = raster
        .data()
        .iter()
        .map(|&value| {
            let absent = raster.is_nodata(value);
            let converted = match translation.scale {
                Some(_) if absent => return scaled_absent,
                Some(scale) => {
                    precision.stored(precision.stored(value) * scale.multiply + scale.add)
                }
                // gdal_translate converts an unscaled nodata cell as the sentinel value it holds
                None if absent && is_integer(output) => sentinel.unwrap_or(value),
                None if absent => return f64::NAN,
                None => value,
            };
            match is_integer(output) {
                true => precision.rounded_half_away(converted),
                false => converted,
            }
        })
        .collect();
    saturated(
        translation.output,
        raster.width(),
        raster.height(),
        raster.cell_size,
        values,
    )
}

impl Transform for Translate {
    fn identity(&self) -> String {
        format!("Translate bands={:?}", self.bands)
    }

    fn constraint(&self) -> Constraint {
        let outputs = self.bands.iter().map(|band| band.output).collect();
        let value_kinds = self
            .bands
            .iter()
            .map(|band| self.input.value_kinds.band(band.source))
            .collect();
        Constraint::Derived {
            input: CapsSet::one(CapsPattern::Raster(RasterPattern {
                dtypes: SetField::one(self.input.dtypes.clone()),
                bands: SetField::one(self.input.bands),
                ..RasterPattern::default()
            })),
            passthrough: FieldMask {
                dtypes: false,
                bands: false,
                value_kinds: false,
                ..FieldMask::ALL
            },
            output: CapsPattern::Raster(RasterPattern {
                dtypes: SetField::one(BandDtypes::from_bands(outputs)),
                bands: SetField::one(self.band_count),
                value_kinds: SetField::one(BandKinds::from_bands(value_kinds)),
                ..RasterPattern::default()
            }),
        }
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(*out)
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let input = input.raster()?.crop_to(&out.bbox);
        let bands = self
            .bands
            .iter()
            .map(|translation| {
                let band = input
                    .bands
                    .band(translation.source)
                    .expect("negotiated bands");
                translated_band(band, translation)
            })
            .collect::<Result<_>>()?;
        Ok(Chunk::Raster(RasterChunk {
            bands: RasterBands::new(bands)?,
            bbox: input.bbox,
            resolution: input.resolution,
            crs: input.crs.clone(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use terrano_core::SampleGrid;

    use super::*;
    use crate::caps::{Crs, ResRange, ValueKind};

    fn translation(output: Dtype, scale: Option<LinearScale>) -> BandTranslation {
        BandTranslation {
            source: 0,
            scale,
            output,
        }
    }

    fn row_f32(values: &[f32]) -> TypedBand {
        TypedBand::F32(SampleGrid::new(values.len(), 1, 1.0, values.to_vec()).expect("one row"))
    }

    fn row_u8(values: &[u8], nodata: Option<u8>) -> TypedBand {
        let samples = SampleGrid::new(values.len(), 1, 1.0, values.to_vec()).expect("one row");
        TypedBand::U8 { samples, nodata }
    }

    fn i16_values(band: &TypedBand) -> (Vec<i16>, Option<i16>) {
        match band {
            TypedBand::I16 { samples, nodata } => (samples.values().to_vec(), *nodata),
            other => panic!("not an i16 band: {:?}", other.format()),
        }
    }

    fn u8_values(band: &TypedBand) -> (Vec<u8>, Option<u8>) {
        match band {
            TypedBand::U8 { samples, nodata } => (samples.values().to_vec(), *nodata),
            other => panic!("not a u8 band: {:?}", other.format()),
        }
    }

    #[test]
    fn unscaled_conversion_rounds_half_away_from_zero_and_saturates() {
        let heights = row_f32(&[2.5, -2.5, 0.4, -0.6, 40_000.0, -40_000.0, f32::NAN]);
        let output = Dtype::I16 { nodata: None };
        let (values, nodata) =
            i16_values(&translated_band(&heights, &translation(output, None)).unwrap());
        assert_eq!(values, [3, -3, 0, -1, i16::MAX, i16::MIN, 0]);
        assert_eq!(nodata, None);
    }

    #[test]
    fn unscaled_nodata_cells_keep_their_sentinel_in_integers_and_turn_nan_in_floats() {
        let codes = row_u8(&[255, 7, 0], Some(255));
        let output = output_nodata(Dtype::of(&codes), SampleFormat::I16, &OutputNodata::Source)
            .expect("255 is an i16 value");
        let (values, nodata) =
            i16_values(&translated_band(&codes, &translation(output, None)).unwrap());
        assert_eq!(values, [255, 7, 0]);
        assert_eq!(nodata, Some(255));

        let floats = translated_band(&codes, &translation(Dtype::F32, None)).unwrap();
        let TypedBand::F32(samples) = floats else {
            panic!("not an f32 band");
        };
        assert!(samples.values()[0].is_nan());
        assert_eq!(&samples.values()[1..], [7.0, 0.0]);
    }

    #[test]
    fn scaling_leaves_nodata_cells_at_the_output_nodata_and_clamps_the_rest() {
        let codes = row_u8(&[80, 10, 55, 100, 200], Some(80));
        let scale = LinearScale::between((10.0, 100.0), Some((0.0, 200.0)), SampleFormat::U8)
            .expect("a range");
        let output = Dtype::U8 { nodata: Some(80) };
        let (values, nodata) =
            u8_values(&translated_band(&codes, &translation(output, Some(scale))).unwrap());
        // 55 scales to exactly 100 and 200 to 422, past the byte range
        assert_eq!(values, [80, 0, 100, 200, 255]);
        assert_eq!(nodata, Some(80));
    }

    #[test]
    fn scaling_without_a_destination_spans_the_output_type() {
        let byte = LinearScale::between((0.0, 10.0), None, SampleFormat::U8).expect("a range");
        assert_eq!(byte.multiply * 10.0 + byte.add, 255.0);
        let float = LinearScale::between((0.0, 10.0), None, SampleFormat::F32).expect("a range");
        assert_eq!((float.add, float.multiply * 10.0 + float.add), (0.0, 1.0));
        let flat = LinearScale::between((5.0, 5.0), None, SampleFormat::U8).expect("a range");
        assert!((flat.multiply - 2550.0).abs() < 1e-6);
    }

    #[test]
    fn output_nodata_follows_gdal_translate() {
        let sentinel = Dtype::I16 {
            nodata: Some(i16::MIN),
        };
        let dropped = output_nodata(sentinel, SampleFormat::U8, &OutputNodata::Source);
        assert_eq!(dropped.expect("a dtype"), Dtype::U8 { nodata: None });
        let assigned = output_nodata(
            sentinel,
            SampleFormat::U8,
            &OutputNodata::Value("255".into()),
        );
        assert_eq!(assigned.expect("a dtype"), Dtype::U8 { nodata: Some(255) });
        let unset = output_nodata(sentinel, SampleFormat::I16, &OutputNodata::Unset);
        assert_eq!(unset.expect("a dtype"), Dtype::I16 { nodata: None });
        assert!(
            output_nodata(
                sentinel,
                SampleFormat::F32,
                &OutputNodata::Value("0".into())
            )
            .is_err()
        );
        assert!(
            output_nodata(
                sentinel,
                SampleFormat::U8,
                &OutputNodata::Value("300".into())
            )
            .is_err()
        );
    }

    #[test]
    fn selected_bands_set_the_output_caps_in_their_order() {
        let input = RasterCaps {
            dtypes: BandDtypes::from_bands(vec![Dtype::F32, Dtype::U8 { nodata: Some(0) }]),
            bands: 2,
            crs: Crs::wgs84(),
            resolution: ResRange::ANY,
            chunk_px: 256,
            value_kinds: BandKinds::from_bands(vec![ValueKind::Continuous, ValueKind::Categorical]),
            masked: false,
        };
        let options = |bands: Vec<usize>| TranslateOptions {
            bands,
            format: None,
            scales: None,
            nodata: OutputNodata::Source,
        };
        let translate = Translate::new(&input, options(vec![1, 0])).expect("two bands");
        let Constraint::Derived {
            output: CapsPattern::Raster(output),
            ..
        } = translate.constraint()
        else {
            panic!("translate derives a raster");
        };
        let expected_dtypes =
            BandDtypes::from_bands(vec![Dtype::U8 { nodata: Some(0) }, Dtype::F32]);
        assert_eq!(output.dtypes, SetField::one(expected_dtypes));
        assert_eq!(output.bands, SetField::one(2));
        let expected_kinds =
            BandKinds::from_bands(vec![ValueKind::Categorical, ValueKind::Continuous]);
        assert_eq!(output.value_kinds, SetField::one(expected_kinds));
        assert!(Translate::new(&input, options(vec![2])).is_err());
    }
}
