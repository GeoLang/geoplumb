use std::f64::consts::PI;
use std::fs;
use std::ops::Range;
use std::path::Path;

use terrano_core::TypedBand;

use crate::bands::narrowed;
use crate::caps::Dtype;
use crate::elements::dimap::{parsed_document, text_at};
use crate::elements::rpc::{KeywordText, in_file, sibling};
use crate::elements::sensor_ortho::{LevelRatio, Radiometry, SceneWindow};
use crate::elements::translate::LinearScale;
use crate::elements::xml::Element;
use crate::error::Result;

pub(crate) struct ReflectanceScales(Vec<LinearScale>);

impl Radiometry for ReflectanceScales {
    fn identity(&self) -> String {
        format!("{:?}", self.0)
    }

    fn calibrated(
        &self,
        bands: &[TypedBand],
        _window: &SceneWindow,
        _ratio: LevelRatio,
    ) -> Result<Vec<TypedBand>> {
        bands
            .iter()
            .zip(&self.0)
            .map(|(band, scale)| {
                let values = band
                    .to_raster()?
                    .data()
                    .iter()
                    .map(|pixel| pixel * scale.multiply + scale.add)
                    .collect();
                narrowed(Dtype::F32, band.width(), band.height(), 1.0, values)
            })
            .collect()
    }
}

struct BandRadiometry {
    radiance: LinearScale,
    solar_irradiance: f64,
}

fn number(file: &Path, name: &str, text: &str) -> Result<f64> {
    text.trim()
        .parse()
        .ok()
        .filter(|value: &f64| value.is_finite())
        .ok_or_else(|| in_file(file, format!("has {name} {text:?}, which is no number")))
}

fn positive_number(file: &Path, name: &str, text: &str) -> Result<f64> {
    match number(file, name, text)? {
        value if value > 0.0 => Ok(value),
        value => Err(in_file(file, format!("has {name} {value}, not above 0"))),
    }
}

fn squared_sun_distance(file: &Path, acquisition_date: &str) -> Result<f64> {
    // otb's VarSol counts no february 29
    const DAYS_BEFORE_MONTH: [u32; 12] = [0, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334];
    let field = |range: Range<usize>| acquisition_date.get(range)?.parse::<u32>().ok();
    let day_of_year = field(5..7)
        .and_then(|month| DAYS_BEFORE_MONTH.get((month as usize).checked_sub(1)?))
        .and_then(|days| Some(days + field(8..10)?))
        .ok_or_else(|| in_file(file, format!("has acquisition date {acquisition_date:?}")))?;
    // the 6s code's earth to sun distance in astronomical units, as in otb's VarSol
    let orbit_angle = (0.9856 * (f64::from(day_of_year) - 4.0)).to_radians();
    Ok((1.0 - 0.01673 * orbit_angle.cos()).powi(2))
}

fn reflectance_scales(
    bands: Vec<BandRadiometry>,
    sun_elevation_degrees: f64,
    squared_sun_distance: f64,
) -> ReflectanceScales {
    let sun_height = sun_elevation_degrees.to_radians().sin();
    let scales = bands
        .into_iter()
        .map(|band| {
            let reflectance_per_radiance =
                PI * squared_sun_distance / (band.solar_irradiance * sun_height);
            LinearScale {
                multiply: band.radiance.multiply * reflectance_per_radiance,
                add: band.radiance.add * reflectance_per_radiance,
            }
        })
        .collect();
    ReflectanceScales(scales)
}

fn inverse_gain_and_bias(dim: &Path, measurement: &Element) -> Result<LinearScale> {
    let gain = positive_number(dim, "GAIN", text_at(measurement, dim, "GAIN")?)?;
    Ok(LinearScale {
        multiply: 1.0 / gain,
        add: number(dim, "BIAS", text_at(measurement, dim, "BIAS")?)?,
    })
}

pub(crate) fn dimap_reflectance_scales(dim: &Path, band_count: usize) -> Result<ReflectanceScales> {
    let document = parsed_document(dim)?;
    let profile = text_at(&document, dim, "Metadata_Identification.METADATA_PROFILE")?;
    if profile.eq_ignore_ascii_case("PNEO_SENSOR") {
        return Err(in_file(
            dim,
            format!("is a {profile} product, and toa_reflectance reads Pleiades and SPOT 6/7"),
        ));
    }
    let processing = text_at(
        &document,
        dim,
        "Processing_Information.Product_Settings.Radiometric_Settings.RADIOMETRIC_PROCESSING",
    )?;
    let is_surface_reflectance = match processing {
        // airbus writes LINEAR_STRETCH for a BASIC product at 8 bits
        "BASIC" | "LINEAR_STRETCH" => false,
        "REFLECTANCE" => true,
        _ => {
            return Err(in_file(
                dim,
                format!(
                    "has RADIOMETRIC_PROCESSING {processing}, whose pixels do not convert back to radiance"
                ),
            ));
        }
    };
    let measurements_path =
        "Radiometric_Data.Radiometric_Calibration.Instrument_Calibration.Band_Measurement_List";
    let measurements = document
        .path_ignoring_case(measurements_path)
        .ok_or_else(|| in_file(dim, format!("has no {measurements_path}")))?;
    let measurement = |kind: &str, band: &str| {
        measurements
            .children
            .iter()
            .filter(|measurement| measurement.name.eq_ignore_ascii_case(kind))
            .find(|measurement| {
                measurement
                    .child_ignoring_case("BAND_ID")
                    .is_some_and(|id| id.text.trim() == band)
            })
            .ok_or_else(|| in_file(dim, format!("has no {kind} of band {band}")))
    };
    // image files are in display order, and Pleiades lists its measurements from B0 to B3
    let channels = [
        "RED_CHANNEL",
        "GREEN_CHANNEL",
        "BLUE_CHANNEL",
        "ALPHA_CHANNEL",
    ];
    if band_count > channels.len() {
        return Err(in_file(dim, format!("has {band_count} bands")));
    }
    let bands = channels[..band_count]
        .iter()
        .map(|channel| {
            let path = format!("Raster_Data.Raster_Display.Band_Display_Order.{channel}");
            let band = text_at(&document, dim, &path)?;
            let unscaled = match is_surface_reflectance {
                true => inverse_gain_and_bias(dim, measurement("Band_Reflectance", band)?)?,
                false => LinearScale {
                    multiply: 1.0,
                    add: 0.0,
                },
            };
            let to_radiance = inverse_gain_and_bias(dim, measurement("Band_Radiance", band)?)?;
            let radiance = LinearScale {
                multiply: unscaled.multiply * to_radiance.multiply,
                add: unscaled.add * to_radiance.multiply + to_radiance.add,
            };
            let irradiance = text_at(measurement("Band_Solar_Irradiance", band)?, dim, "VALUE")?;
            let solar_irradiance = positive_number(dim, "solar irradiance", irradiance)?;
            // otb's PleiadesImageMetadataInterface knows products with 999 in place of the irradiance
            if solar_irradiance == 999.0 {
                return Err(in_file(
                    dim,
                    format!("has the placeholder 999 as the solar irradiance of band {band}"),
                ));
            }
            Ok(BandRadiometry {
                radiance,
                solar_irradiance,
            })
        })
        .collect::<Result<Vec<BandRadiometry>>>()?;
    let use_area = document
        .path_ignoring_case("Geometric_Data.Use_Area")
        .ok_or_else(|| in_file(dim, "has no Geometric_Data.Use_Area".to_string()))?;
    let center = use_area
        .children
        .iter()
        .find(|values| {
            values
                .child_ignoring_case("LOCATION_TYPE")
                .is_some_and(|location| location.text.trim() == "Center")
        })
        .ok_or_else(|| {
            in_file(
                dim,
                "has no Located_Geometric_Values of its Center".to_string(),
            )
        })?;
    let sun_elevation = text_at(center, dim, "Solar_Incidences.SUN_ELEVATION")?;
    let strip = document
        .descendant_ignoring_case("Strip_Source")
        .ok_or_else(|| in_file(dim, "has no Strip_Source".to_string()))?;
    Ok(reflectance_scales(
        bands,
        positive_number(dim, "SUN_ELEVATION", sun_elevation)?,
        squared_sun_distance(dim, text_at(strip, dim, "IMAGING_DATE")?)?,
    ))
}

// otb's WorldView2ImageMetadataInterface has these in watts per square metre and micrometre, and bandwidths in micrometres
const WORLDVIEW_2_IRRADIANCES: [(&str, f64); 9] = [
    ("P", 1580.8140),
    ("C", 1758.2229),
    ("B", 1974.2416),
    ("G", 1856.4104),
    ("Y", 1738.4791),
    ("R", 1559.4555),
    ("RE", 1342.0695),
    ("N", 1069.7302),
    ("N2", 861.2866),
];

const QUICKBIRD_IRRADIANCES: [(&str, f64); 5] = [
    ("P", 1381.79),
    ("B", 1924.59),
    ("G", 1843.08),
    ("R", 1574.77),
    ("N", 1113.71),
];

const QUICKBIRD_BANDWIDTHS: [(&str, f64); 5] = [
    ("P", 0.398),
    ("B", 0.068),
    ("G", 0.099),
    ("R", 0.071),
    ("N", 0.114),
];

pub(crate) fn digital_globe_reflectance_scales(
    image: &Path,
    band_count: usize,
) -> Result<ReflectanceScales> {
    let stem = image
        .file_stem()
        .and_then(|stem| stem.to_str())
        .ok_or_else(|| in_file(image, "has no file name".to_string()))?;
    let imd = sibling(image, &format!("{stem}.IMD"))?.ok_or_else(|| {
        in_file(
            image,
            format!("has no {stem}.IMD beside it, which toa_reflectance reads"),
        )
    })?;
    let text = fs::read_to_string(&imd).map_err(|e| in_file(&imd, e.to_string()))?;
    let keywords = KeywordText::parse(&text).map_err(|message| in_file(&imd, message))?;
    let value = |name: &str| {
        keywords
            .get(name)
            .map(|value| value.trim_matches('"'))
            .ok_or_else(|| in_file(&imd, format!("has no {name}")))
    };
    let positive = |name: &str| positive_number(&imd, name, value(name)?);
    let bits_per_pixel = value("bitsPerPixel")?;
    if bits_per_pixel != "16" {
        return Err(in_file(
            &imd,
            format!("has bitsPerPixel {bits_per_pixel}, and toa_reflectance reads 16 bit products"),
        ));
    }
    if let Some(enhancement) = keywords.get("radiometricEnhancement")
        && enhancement.trim_matches('"') != "Off"
    {
        return Err(in_file(
            &imd,
            format!(
                "has radiometricEnhancement {enhancement}, and its pixels are no digital numbers"
            ),
        ));
    }
    let satellite = value("IMAGE_1.satId")?;
    let solar_irradiances: &[(&str, f64)] = match satellite {
        "WV02" => &WORLDVIEW_2_IRRADIANCES,
        "QB02" if value("generationTime")? < "2003-06-06" => {
            return Err(in_file(
                &imd,
                "is a QuickBird product from before 2003-06-06, whose absCalFactor digitalglobe revised"
                    .to_string(),
            ));
        }
        "QB02" => &QUICKBIRD_IRRADIANCES,
        _ => {
            return Err(in_file(
                &imd,
                format!("has satId {satellite}, and toa_reflectance reads WV02 and QB02"),
            ));
        }
    };
    let of_band = |table: &[(&str, f64)], band: &str| {
        table
            .iter()
            .find(|(name, _)| *name == band)
            .map(|(_, value)| *value)
            .ok_or_else(|| in_file(&imd, format!("has {satellite} band {band}")))
    };
    let bands = keywords
        .names()
        .filter_map(|name| name.strip_prefix("BAND_")?.strip_suffix(".absCalFactor"))
        .map(|band| {
            let effective_bandwidth = match satellite {
                "QB02" => of_band(&QUICKBIRD_BANDWIDTHS, band)?,
                _ => positive(&format!("BAND_{band}.effectiveBandwidth"))?,
            };
            Ok(BandRadiometry {
                radiance: LinearScale {
                    multiply: positive(&format!("BAND_{band}.absCalFactor"))? / effective_bandwidth,
                    add: 0.0,
                },
                solar_irradiance: of_band(solar_irradiances, band)?,
            })
        })
        .collect::<Result<Vec<BandRadiometry>>>()?;
    if bands.len() != band_count {
        return Err(in_file(
            &imd,
            format!(
                "has {} BAND groups, and the image has {band_count} bands",
                bands.len()
            ),
        ));
    }
    // imd files have meanSunEl or sunEl, as in otb's WorldView2ImageMetadataInterface
    let sun_elevation = match keywords.get("IMAGE_1.sunEl") {
        Some(_) => positive("IMAGE_1.sunEl")?,
        None => positive("IMAGE_1.meanSunEl")?,
    };
    Ok(reflectance_scales(
        bands,
        sun_elevation,
        squared_sun_distance(&imd, value("IMAGE_1.firstLineTime")?)?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dim_scales(edit: impl Fn(String) -> String) -> Result<Vec<LinearScale>> {
        let measurement = |kind: &str, band: &str, values: &str| {
            format!("<{kind}><BAND_ID>{band}</BAND_ID>{values}</{kind}>")
        };
        let mut measurements = String::new();
        for (band, gain, bias, irradiance) in
            [("B0", "9.59", "0", "1915"), ("B2", "10.33", "3", "1594")]
        {
            let radiance = format!("<GAIN>{gain}</GAIN><BIAS>{bias}</BIAS>");
            measurements +=
                &measurement("Band_Reflectance", band, "<GAIN>10000</GAIN><BIAS>0</BIAS>");
            measurements += &measurement("Band_Radiance", band, &radiance);
            let value = format!("<VALUE>{irradiance}</VALUE>");
            measurements += &measurement("Band_Solar_Irradiance", band, &value);
        }
        let values_at = |location: &str, elevation: &str| {
            format!(
                "<Located_Geometric_Values><LOCATION_TYPE>{location}</LOCATION_TYPE>\
                 <Solar_Incidences><SUN_ELEVATION>{elevation}</SUN_ELEVATION></Solar_Incidences>\
                 </Located_Geometric_Values>"
            )
        };
        let use_area = values_at("TopLeft", "10") + &values_at("Center", "27.5114755695954");
        let text = format!(
            "<Dimap_Document><Metadata_Identification><METADATA_PROFILE>PHR_SENSOR\
             </METADATA_PROFILE></Metadata_Identification><Processing_Information>\
             <Product_Settings><Radiometric_Settings><RADIOMETRIC_PROCESSING>BASIC\
             </RADIOMETRIC_PROCESSING></Radiometric_Settings></Product_Settings>\
             </Processing_Information><Raster_Data><Raster_Display><Band_Display_Order>\
             <RED_CHANNEL>B2</RED_CHANNEL><GREEN_CHANNEL>B0</GREEN_CHANNEL>\
             </Band_Display_Order></Raster_Display></Raster_Data><Radiometric_Data>\
             <Radiometric_Calibration><Instrument_Calibration><Band_Measurement_List>\
             {measurements}</Band_Measurement_List></Instrument_Calibration>\
             </Radiometric_Calibration></Radiometric_Data><Geometric_Data><Use_Area>{use_area}\
             </Use_Area></Geometric_Data><Dataset_Sources><Source_Identification><Strip_Source>\
             <IMAGING_DATE>2012-11-15</IMAGING_DATE></Strip_Source></Source_Identification>\
             </Dataset_Sources></Dimap_Document>"
        );
        let directory = tempfile::tempdir().unwrap();
        let dim = directory.path().join("DIM_x.XML");
        fs::write(&dim, edit(text)).unwrap();
        dimap_reflectance_scales(&dim, 2).map(|scales| scales.0)
    }

    fn assert_close(got: f64, expected: f64) {
        assert!(
            (got - expected).abs() < 1e-6 * expected,
            "{got}, expected {expected}"
        );
    }

    #[test]
    fn dimap_bands_take_the_gains_of_their_display_channel() {
        let scales = dim_scales(|text| text).unwrap();
        // otb 10.0.0's OpticalCalibration multiplies its phr_pan.tif, of this date and sun, by this at irradiance 1548 and gain 11.36
        let per_radiance = 0.000_378_395_4 * 1548.0 * 11.36;
        assert_close(scales[0].multiply, per_radiance / 1594.0 / 10.33);
        assert_close(scales[0].add, per_radiance / 1594.0 * 3.0);
        assert_close(scales[1].multiply, per_radiance / 1915.0 / 9.59);
        assert_eq!(scales[1].add, 0.0);
    }

    #[test]
    fn a_reflectance_product_is_scaled_back_to_radiance_first() {
        let basic = dim_scales(|text| text).unwrap();
        let reflectance = dim_scales(|text| text.replace("BASIC", "REFLECTANCE")).unwrap();
        for (basic, reflectance) in basic.iter().zip(&reflectance) {
            assert_close(reflectance.multiply, basic.multiply / 10000.0);
            assert_eq!(reflectance.add, basic.add);
        }
    }

    #[test]
    fn products_without_a_path_back_to_radiance_are_refused() {
        for (value, replacement, named) in [
            ("BASIC", "DISPLAY", "RADIOMETRIC_PROCESSING DISPLAY"),
            ("PHR_SENSOR", "PNEO_SENSOR", "PNEO_SENSOR"),
            ("<VALUE>1594<", "<VALUE>999<", "irradiance of band B2"),
            ("<GAIN>9.59<", "<GAIN>0<", "GAIN"),
            (">Center<", ">Bottom<", "Center"),
            ("2012-11-15", "2012-13-15", "2012-13-15"),
        ] {
            let error = dim_scales(|text| text.replace(value, replacement)).unwrap_err();
            assert!(error.to_string().contains(named), "{error}");
        }
    }

    fn imd_scales(satellite: &str, edit: impl Fn(String) -> String) -> Result<Vec<LinearScale>> {
        let text = format!(
            "generationTime = 2010-01-11T19:51:30.000000Z;\nbandId = \"Multi\";\n\
             bitsPerPixel = 16;\nradiometricEnhancement = \"Off\";\n\
             BEGIN_GROUP = BAND_B\n\tabsCalFactor = 0.007291212;\n\teffectiveBandwidth = 0.0543;\n\
             END_GROUP = BAND_B\nBEGIN_GROUP = BAND_R\n\tabsCalFactor = 0.004569992;\n\
             \teffectiveBandwidth = 0.0574;\nEND_GROUP = BAND_R\nBEGIN_GROUP = IMAGE_1\n\
             \tsatId = \"{satellite}\";\n\tfirstLineTime = 2009-12-10T10:30:18.142149Z;\n\
             \tmeanSunEl = 24.9;\nEND_GROUP = IMAGE_1\nEND;\n"
        );
        let directory = tempfile::tempdir().unwrap();
        fs::write(directory.path().join("x.IMD"), edit(text)).unwrap();
        digital_globe_reflectance_scales(&directory.path().join("x.TIL"), 2).map(|scales| scales.0)
    }

    #[test]
    fn imd_bands_take_the_irradiance_of_their_group() {
        let scales = imd_scales("WV02", |text| text).unwrap();
        // otb 10.0.0's OpticalCalibration on its WV2_MUL_ROI_1000_100.tif, bands 2 and 5
        assert_close(scales[0].multiply, 0.000_492_207_55);
        assert_close(scales[1].multiply, 0.000_369_470_04);
    }

    #[test]
    fn imd_files_of_other_products_are_refused() {
        for (satellite, value, replacement, named) in [
            ("WV03", "", "", "WV03"),
            ("QB02", "2010-01-11", "2003-01-11", "2003-06-06"),
            ("WV02", "\"Off\"", "\"ACOMP\"", "ACOMP"),
            (
                "WV02",
                "bitsPerPixel = 16",
                "bitsPerPixel = 8",
                "bitsPerPixel",
            ),
            ("WV02", "BAND_R", "BAND_X", "band X"),
        ] {
            let error = imd_scales(satellite, |text| text.replace(value, replacement)).unwrap_err();
            assert!(error.to_string().contains(named), "{error}");
        }
    }
}
