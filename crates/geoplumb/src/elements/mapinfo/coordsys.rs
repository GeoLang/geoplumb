mod tables;

use projicio_core::epsg;
use projicio_core::iso19111::authority_factory::create_coordinate_reference_system;
use projicio_core::iso19111::datum::datum_name_from_wkt1;
use projicio_core::iso19111::operation::ParameterValue;
use projicio_core::iso19111::{self, WktDialect, WktLayout};
use projicio_core::registry::CrsCode;

use self::ParameterSource::{Constant, Parameter};
use self::tables::{DATUMS, LAMBERT_CONIC_CONFORMAL_CRSES, MapInfoDatum, SPHEROIDS, UNITS};
use super::{atoi, tokens};
use crate::caps::{Crs, epsg_identifier};
use crate::elements::ogr_text::{gdal_atof, printf_g};

#[derive(Default)]
pub(super) struct ProjectionInfo {
    pub projection_id: u8,
    pub ellipsoid_id: u8,
    pub units_id: u8,
    pub projection_parameters: [f64; 7],
    pub datum_id: i16,
    pub datum_shift: [f64; 3],
    pub datum_parameters: [f64; 5],
}

pub(super) fn projection_info_from_coordsys(text: &str) -> Result<ProjectionInfo, String> {
    let mut info = ProjectionInfo::default();
    let mut coordsys = text.trim_start_matches(' ').as_bytes();
    if coordsys.len() > 8 && coordsys[..8].eq_ignore_ascii_case(b"CoordSys") {
        coordsys = &coordsys[9..];
    }
    let mut fields: Vec<String> = tokens(coordsys, b" ,")
        .iter()
        .map(|field| String::from_utf8_lossy(field).into_owned())
        .collect();
    if let Some(bounds) = fields
        .iter()
        .position(|field| field.eq_ignore_ascii_case("Bounds"))
    {
        fields.truncate(bounds);
    }

    let mut rest = if fields.len() >= 3
        && fields[0].eq_ignore_ascii_case("Earth")
        && fields[1].eq_ignore_ascii_case("Projection")
    {
        let projection_id = atoi(fields[2].as_bytes());
        let projection_id = match projection_id {
            3000.. => projection_id - 3000,
            2000.. => projection_id - 2000,
            1000.. => projection_id - 1000,
            _ => projection_id,
        };
        info.projection_id = projection_id as u8;
        &fields[3..]
    } else if fields.len() >= 2 && fields[0].eq_ignore_ascii_case("NonEarth") {
        match &fields[2..] {
            [units, rest @ ..] if units.eq_ignore_ascii_case("Units") => rest,
            rest => rest,
        }
    } else {
        return Err(format!(
            "CoordSys {text:?} starts with neither Earth Projection nor NonEarth"
        ));
    };

    let mut datum = 0;
    if info.projection_id != 0
        && let [first, tail @ ..] = rest
    {
        datum = atoi(first.as_bytes());
        rest = tail;
    }

    let custom_datum = datum == 999 || datum == 9999;
    if custom_datum && rest.len() >= 4 {
        info.ellipsoid_id = atoi(rest[0].as_bytes()) as u8;
        info.datum_shift = [
            gdal_atof(&rest[1]),
            gdal_atof(&rest[2]),
            gdal_atof(&rest[3]),
        ];
        rest = &rest[4..];
        if datum == 9999 && rest.len() >= 5 {
            for (parameter, field) in info.datum_parameters.iter_mut().zip(rest) {
                *parameter = gdal_atof(field);
            }
            rest = &rest[5..];
        }
    } else if !custom_datum {
        // gdal's MITABCoordSys2TABProjInfo reads an unknown datum number as WGS 84, the first datum
        let known = DATUMS
            .iter()
            .find(|known| i32::from(known.mapinfo_datum_id) == datum)
            .unwrap_or(&DATUMS[0]);
        info.ellipsoid_id = known.ellipsoid_id;
        info.datum_id = known.mapinfo_datum_id;
        info.datum_shift = known.shift;
        info.datum_parameters = known.parameters;
    }

    if let [units, tail @ ..] = rest {
        info.units_id = if units.starts_with(|first: char| first.is_ascii_digit()) {
            atoi(units.as_bytes()) as u8
        } else {
            // gdal's TABUnitIdFromString returns -1 for an unknown name, stored as 255
            UNITS
                .iter()
                .find(|unit| unit.abbreviation.eq_ignore_ascii_case(units))
                .map_or(u8::MAX, |unit| unit.id)
        };
        rest = tail;
    }

    for (parameter, field) in info.projection_parameters.iter_mut().zip(rest) {
        *parameter = gdal_atof(field);
    }
    Ok(info)
}

fn nearly_equal(a: f64, b: f64) -> bool {
    // gdal's TAB_EQUAL
    (a - b).abs() < 1.0e-10
}

#[derive(Clone, Copy)]
enum ParameterSource {
    Parameter(usize),
    Constant(f64),
}

struct ProjectionMethod {
    name: String,
    parameters: Vec<(&'static str, f64)>,
}

fn projection_method(projection_id: u8, values: &[f64; 7]) -> ProjectionMethod {
    const ORIGIN_AND_FALSE_ORIGIN: &[(&str, ParameterSource)] = &[
        ("latitude_of_origin", Parameter(1)),
        ("central_meridian", Parameter(0)),
        ("false_easting", Parameter(2)),
        ("false_northing", Parameter(3)),
    ];
    const ORIGIN_SCALE_AND_FALSE_ORIGIN: &[(&str, ParameterSource)] = &[
        ("latitude_of_origin", Parameter(1)),
        ("central_meridian", Parameter(0)),
        ("scale_factor", Parameter(2)),
        ("false_easting", Parameter(3)),
        ("false_northing", Parameter(4)),
    ];
    const LAMBERT_CONIC_CONFORMAL: &[(&str, ParameterSource)] = &[
        ("latitude_of_origin", Parameter(1)),
        ("central_meridian", Parameter(0)),
        ("standard_parallel_1", Parameter(2)),
        ("standard_parallel_2", Parameter(3)),
        ("false_easting", Parameter(4)),
        ("false_northing", Parameter(5)),
    ];
    const CENTER_AND_STANDARD_PARALLELS: &[(&str, ParameterSource)] = &[
        ("latitude_of_center", Parameter(1)),
        ("longitude_of_center", Parameter(0)),
        ("standard_parallel_1", Parameter(2)),
        ("standard_parallel_2", Parameter(3)),
        ("false_easting", Parameter(4)),
        ("false_northing", Parameter(5)),
    ];
    const CENTER: &[(&str, ParameterSource)] = &[
        ("latitude_of_center", Parameter(1)),
        ("longitude_of_center", Parameter(0)),
        ("false_easting", Constant(0.0)),
        ("false_northing", Constant(0.0)),
    ];
    const CENTRAL_MERIDIAN: &[(&str, ParameterSource)] = &[
        ("central_meridian", Parameter(0)),
        ("false_easting", Constant(0.0)),
        ("false_northing", Constant(0.0)),
    ];
    const LONGITUDE_OF_CENTER: &[(&str, ParameterSource)] = &[
        ("longitude_of_center", Parameter(0)),
        ("false_easting", Constant(0.0)),
        ("false_northing", Constant(0.0)),
    ];
    // the names and parameters are those gdal's OGRSpatialReference setters export to WKT1
    let (name, sources): (&str, &[(&str, ParameterSource)]) = match projection_id {
        2 => (
            "Cylindrical_Equal_Area",
            &[
                ("standard_parallel_1", Parameter(1)),
                ("central_meridian", Parameter(0)),
                ("false_easting", Parameter(2)),
                ("false_northing", Parameter(3)),
            ],
        ),
        3 => ("Lambert_Conformal_Conic_2SP", LAMBERT_CONIC_CONFORMAL),
        4 | 29 => ("Lambert_Azimuthal_Equal_Area", CENTER),
        5 | 28 => ("Azimuthal_Equidistant", CENTER),
        6 => ("Equidistant_Conic", CENTER_AND_STANDARD_PARALLELS),
        7 => (
            "Hotine_Oblique_Mercator",
            &[
                ("latitude_of_center", Parameter(1)),
                ("longitude_of_center", Parameter(0)),
                ("azimuth", Parameter(2)),
                ("rectified_grid_angle", Constant(90.0)),
                ("scale_factor", Parameter(3)),
                ("false_easting", Parameter(4)),
                ("false_northing", Parameter(5)),
            ],
        ),
        8 | 21 | 22 | 23 | 24 | 34 => ("Transverse_Mercator", ORIGIN_SCALE_AND_FALSE_ORIGIN),
        9 => ("Albers_Conic_Equal_Area", CENTER_AND_STANDARD_PARALLELS),
        10 => (
            "Mercator_1SP",
            &[
                ("central_meridian", Parameter(0)),
                ("scale_factor", Constant(1.0)),
                ("false_easting", Constant(0.0)),
                ("false_northing", Constant(0.0)),
            ],
        ),
        11 => ("Miller_Cylindrical", LONGITUDE_OF_CENTER),
        12 => ("Robinson", LONGITUDE_OF_CENTER),
        13 => ("Mollweide", CENTRAL_MERIDIAN),
        14 => ("Eckert_IV", CENTRAL_MERIDIAN),
        15 => ("Eckert_VI", CENTRAL_MERIDIAN),
        16 => ("Sinusoidal", LONGITUDE_OF_CENTER),
        17 => ("Gall_Stereographic", CENTRAL_MERIDIAN),
        18 => ("New_Zealand_Map_Grid", ORIGIN_AND_FALSE_ORIGIN),
        19 => (
            "Lambert_Conformal_Conic_2SP_Belgium",
            LAMBERT_CONIC_CONFORMAL,
        ),
        20 => ("Stereographic", ORIGIN_SCALE_AND_FALSE_ORIGIN),
        25 => (
            "Hotine_Oblique_Mercator_Azimuth_Center",
            &[
                ("latitude_of_center", Parameter(1)),
                ("longitude_of_center", Parameter(0)),
                ("azimuth", Constant(90.0)),
                ("rectified_grid_angle", Constant(90.0)),
                ("scale_factor", Constant(1.0)),
                ("false_easting", Parameter(2)),
                ("false_northing", Parameter(3)),
            ],
        ),
        26 => (
            "Mercator_2SP",
            &[
                ("standard_parallel_1", Parameter(1)),
                ("central_meridian", Parameter(0)),
                ("false_easting", Constant(0.0)),
                ("false_northing", Constant(0.0)),
            ],
        ),
        27 => ("Polyconic", ORIGIN_AND_FALSE_ORIGIN),
        30 => ("Cassini_Soldner", ORIGIN_AND_FALSE_ORIGIN),
        31 => ("Oblique_Stereographic", ORIGIN_SCALE_AND_FALSE_ORIGIN),
        32 => (
            "Krovak",
            &[
                ("latitude_of_center", Parameter(1)),
                ("longitude_of_center", Parameter(0)),
                ("azimuth", Parameter(3)),
                ("pseudo_standard_parallel_1", Parameter(2)),
                ("scale_factor", Constant(1.0)),
                ("false_easting", Parameter(4)),
                ("false_northing", Parameter(5)),
            ],
        ),
        33 => ("Equirectangular", ORIGIN_AND_FALSE_ORIGIN),
        35 => (
            "Hotine_Oblique_Mercator",
            &[
                ("latitude_of_center", Parameter(1)),
                ("longitude_of_center", Parameter(0)),
                ("azimuth", Parameter(2)),
                ("rectified_grid_angle", Parameter(3)),
                ("scale_factor", Parameter(4)),
                ("false_easting", Parameter(5)),
                ("false_northing", Parameter(6)),
            ],
        ),
        _ => {
            return ProjectionMethod {
                name: format!("Unhandled MapInfo projection method {projection_id}"),
                parameters: Vec::new(),
            };
        }
    };
    ProjectionMethod {
        name: name.to_string(),
        parameters: sources
            .iter()
            .map(|&(parameter, source)| match source {
                Parameter(index) => (parameter, values[index]),
                Constant(value) => (parameter, value),
            })
            .collect(),
    }
}

struct ProjectedCrsWkt {
    name: &'static str,
    geographic: String,
    method: ProjectionMethod,
    unit: String,
    axis_directions: [&'static str; 2],
    authority: Option<u32>,
    extension: Option<&'static str>,
}

impl ProjectedCrsWkt {
    fn render(&self) -> String {
        let parameters: String = self
            .method
            .parameters
            .iter()
            .map(|(name, value)| format!(",PARAMETER[\"{name}\",{value}]"))
            .collect();
        let authority = self.authority.map_or(String::new(), |code| {
            format!(",AUTHORITY[\"EPSG\",\"{code}\"]")
        });
        let extension = self.extension.map_or(String::new(), |proj4| {
            format!(",EXTENSION[\"PROJ4\",\"{proj4}\"]")
        });
        let [easting, northing] = self.axis_directions;
        format!(
            "PROJCS[\"{}\",{},PROJECTION[\"{}\"]{parameters},{},AXIS[\"Easting\",{easting}],AXIS[\"Northing\",{northing}]{authority}{extension}]",
            self.name, self.geographic, self.method.name, self.unit
        )
    }
}

fn lambert_conic_conformal_1sp(projected_wkt: &str) -> Result<Option<ProjectionMethod>, String> {
    // gdal's convertToOtherProjection to Lambert_Conformal_Conic_1SP, through PROJ's convertToOtherMethod
    let crs = iso19111::Crs::from_wkt(projected_wkt).map_err(|e| e.to_string())?;
    let projected = match &crs {
        iso19111::Crs::Projected(projected) => projected,
        iso19111::Crs::Bound(bound) => match &*bound.source_crs {
            iso19111::Crs::Projected(projected) => projected,
            other => return Err(format!("{} is not a projected crs", other.name())),
        },
        other => return Err(format!("{} is not a projected crs", other.name())),
    };
    let Some(conversion) = projected
        .conversion
        .convert_to_other_method(projected.base_crs.datum().ellipsoid(), 9801)
    else {
        return Ok(None);
    };
    let values = conversion
        .parameter_values
        .iter()
        .map(|parameter| match &parameter.value {
            ParameterValue::Measure(measure) => Ok(measure.value),
            _ => Err(format!(
                "projicio's {} parameter is not a measure",
                parameter.parameter.name
            )),
        })
        .collect::<Result<Vec<f64>, String>>()?;
    // projicio lists the EPSG 9801 parameters in EPSG order
    let [latitude, longitude, scale, easting, northing] = values[..] else {
        return Err(format!(
            "projicio's LCC 1SP conversion has {} parameters",
            values.len()
        ));
    };
    Ok(Some(ProjectionMethod {
        name: "Lambert_Conformal_Conic_1SP".to_string(),
        parameters: vec![
            ("latitude_of_origin", latitude),
            ("central_meridian", longitude),
            ("scale_factor", scale),
            ("false_easting", easting),
            ("false_northing", northing),
        ],
    }))
}

fn target_linear_unit(units_id: u8) -> Option<(&'static str, f64)> {
    // gdal's TABFileGetSpatialRefFromTABProj reads metres for 7 and for an unknown units number
    match units_id {
        0 => Some(("Mile", 1609.344)),
        1 => Some(("Kilometer", 1000.0)),
        2 => Some(("IINCH", 0.0254)),
        3 => Some(("Foot (International)", 0.3048)),
        4 => Some(("IYARD", 0.9144)),
        5 => Some(("Millimeter", 0.001)),
        6 => Some(("Centimeter", 0.01)),
        8 => Some(("Foot_US", 0.3048006096012192)),
        9 => Some(("Nautical Mile", 1852.0)),
        30 => Some(("Link", 0.20116684023368047)),
        31 => Some(("Chain", 20.116684023368047)),
        32 => Some(("Rod", 5.02921005842012)),
        _ => None,
    }
}

fn matches_datum(datum: &MapInfoDatum, info: &ProjectionInfo) -> bool {
    if datum.ellipsoid_id != info.ellipsoid_id {
        return false;
    }
    if info.datum_id > 0 {
        return info.datum_id == datum.mapinfo_datum_id;
    }
    let close = |a: &[f64], b: &[f64]| a.iter().zip(b).all(|(a, b)| nearly_equal(*a, *b));
    close(&datum.shift, &info.datum_shift) && close(&datum.parameters, &info.datum_parameters)
}

fn datum_name(known_datum: Option<&MapInfoDatum>, info: &ProjectionInfo) -> String {
    let printf_15g = |value: f64| printf_g(value, 15);
    let [x, y, z] = info.datum_shift.map(printf_15g);
    let ellipsoid = info.ellipsoid_id;
    let mut name = match known_datum {
        None if info.datum_parameters == [0.0; 5] => format!("MIF 999,{ellipsoid},{x},{y},{z}"),
        None => {
            let [rotation_x, rotation_y, rotation_z, scale, prime_meridian] =
                info.datum_parameters.map(printf_15g);
            format!(
                "MIF 9999,{ellipsoid},{x},{y},{z},{rotation_x},{rotation_y},{rotation_z},{scale},{prime_meridian}"
            )
        }
        Some(known) if !known.name.is_empty() => known.name.to_string(),
        Some(known) => format!("MIF {}", known.mapinfo_datum_id),
    };
    // gdal's TABFileGetSpatialRefFromTABProj writes the datum name into a 200 byte buffer
    name.truncate(199);
    name
}

fn epsg_geographic_wkt(code: u32) -> Result<String, String> {
    create_coordinate_reference_system(code)
        .and_then(|crs| crs.to_wkt_with_axes(WktDialect::Wkt1Gdal, WktLayout::SingleLine))
        .map_err(|e| format!("EPSG:{code}: {e}"))
}

const GOOGLE_MERCATOR_PROJ4: &str = "+proj=merc +a=6378137 +b=6378137 +lat_ts=0.0 +lon_0=0.0 +x_0=0.0 +y_0=0 +k=1.0 +units=m +nadgrids=@null +wktext  +no_defs";

pub(super) fn crs_from_projection_info(info: &ProjectionInfo) -> Result<Option<Crs>, String> {
    if info.projection_id == 0 {
        return Ok(None);
    }
    let parameters = &info.projection_parameters;
    let known_datum = DATUMS.iter().find(|datum| matches_datum(datum, info));
    // gdal's SetGeogCS reaches proj_create_geographic_crs, which renames a WKT1 datum name to the datum it finds
    let mut datum_name = datum_name_from_wkt1(&datum_name(known_datum, info));

    // gdal's TABFileGetSpatialRefFromTABProj uses WGS 84 for an unknown ellipsoid
    let (spheroid_name, semi_major_axis, inverse_flattening) = SPHEROIDS
        .iter()
        .find(|spheroid| spheroid.id == info.ellipsoid_id)
        .map_or(("unknown", 6378137.0, 298.257223563), |spheroid| {
            (
                spheroid.name,
                spheroid.semi_major_axis,
                spheroid.inverse_flattening,
            )
        });

    let prime_meridian_offset = info.datum_parameters[4];
    let prime_meridian_name = if prime_meridian_offset == 0.0 {
        "Greenwich"
    } else if (prime_meridian_offset - 2.337229166667).abs() < 1e-10 {
        "Paris"
    } else {
        "non-Greenwich"
    };

    let to_wgs84 = match known_datum {
        Some(_) => String::new(),
        None => {
            let [x, y, z] = info.datum_shift;
            let [rotation_x, rotation_y, rotation_z, scale, _] = info.datum_parameters;
            // gdal negates the rotations but keeps a zero rotation positive
            let [rotation_x, rotation_y, rotation_z] = [rotation_x, rotation_y, rotation_z]
                .map(|rotation| if rotation == 0.0 { 0.0 } else { -rotation });
            format!(",TOWGS84[{x},{y},{z},{rotation_x},{rotation_y},{rotation_z},{scale}]")
        }
    };

    let google_mercator =
        info.projection_id == 10 && info.datum_id == 157 && info.ellipsoid_id == 54;
    let lambert_93 = info.projection_id == 3
        && info.datum_id == 33
        && info.ellipsoid_id == 0
        && nearly_equal(parameters[0], 3.0)
        && nearly_equal(parameters[1], 46.5);
    let mut projected_name = "unnamed";
    let mut geographic_name = "unnamed";
    if google_mercator {
        projected_name = "WGS 84 / Pseudo-Mercator";
    }
    if lambert_93 {
        projected_name = "RGF93 / Lambert-93";
        geographic_name = "RGF93";
        datum_name = "Reseau_Geodesique_Francais_1993".to_string();
    }

    let geographic_without_axes = format!(
        "GEOGCS[\"{geographic_name}\",DATUM[\"{datum_name}\",SPHEROID[\"{spheroid_name}\",{semi_major_axis},{inverse_flattening}]{to_wgs84}],PRIMEM[\"{prime_meridian_name}\",{prime_meridian_offset}],UNIT[\"degree\",0.0174532925199433,AUTHORITY[\"EPSG\",\"9122\"]]"
    );
    let geographic =
        format!("{geographic_without_axes},AXIS[\"Latitude\",NORTH],AXIS[\"Longitude\",EAST]]");
    // gdal's SetNode reads back the WKT1 gdal writes, where a GEOGCS inside a PROJCS has no AXIS and so is longitude first
    let read_back_geographic = format!("{geographic_without_axes}]");
    let geographic_override = match (info.datum_id, info.ellipsoid_id) {
        // mapinfo gives PRS92 the Clarke 1866 ellipsoid modified for Michigan, EPSG gives it Clarke 1866
        (1031, 8) => Some(4683),
        // mapinfo gives Kertau (RSO) the Everest (India 1956) ellipsoid, EPSG gives it Everest 1830 (RSO 1969)
        (164, 40) => Some(4751),
        _ => None,
    };

    let wkt = if info.projection_id == 1 {
        match geographic_override {
            Some(code) => epsg_geographic_wkt(code)?,
            None => geographic,
        }
    } else {
        let lambert_azimuthal_equal_area = matches!(info.projection_id, 4 | 29);
        // gdal's SetLAEA gives the projected crs an unknown linear unit
        let unit = if lambert_azimuthal_equal_area {
            "UNIT[\"unknown\",1]"
        } else {
            "UNIT[\"metre\",1,AUTHORITY[\"EPSG\",\"9001\"]]"
        };
        // gdal's SetLAEA turns both axes towards the pole when centred on a pole at longitude 0
        let polar = lambert_azimuthal_equal_area && parameters[0] == 0.0;
        let axis_directions = if polar && nearly_equal(parameters[1], 90.0) {
            ["SOUTH", "SOUTH"]
        } else if polar && nearly_equal(parameters[1], -90.0) {
            ["NORTH", "NORTH"]
        } else {
            ["EAST", "NORTH"]
        };
        let mut projected = ProjectedCrsWkt {
            name: projected_name,
            geographic: if google_mercator || lambert_93 {
                read_back_geographic
            } else {
                geographic
            },
            method: projection_method(info.projection_id, parameters),
            unit: unit.to_string(),
            axis_directions,
            authority: None,
            extension: google_mercator.then_some(GOOGLE_MERCATOR_PROJ4),
        };
        let mut epsg_candidate = None;
        if info.projection_id == 3 {
            if let Some(one_standard_parallel) = lambert_conic_conformal_1sp(&projected.render())?
                && nearly_equal(parameters[1], one_standard_parallel.parameters[0].1)
            {
                projected.method = one_standard_parallel;
            }
            for candidate in LAMBERT_CONIC_CONFORMAL_CRSES {
                let same_center = info.datum_id == candidate.mapinfo_datum_id
                    && nearly_equal(parameters[0], candidate.center_longitude)
                    && nearly_equal(parameters[1], candidate.center_latitude);
                // the table has mapinfo's 59.33333333 for EPSG:3301, which has 59.3333333333333
                let same_parallels = nearly_equal(parameters[2], candidate.standard_parallel_1)
                    && (nearly_equal(parameters[3], candidate.standard_parallel_2)
                        || (nearly_equal(candidate.standard_parallel_2, 59.33333333)
                            && nearly_equal(parameters[3], 59.3333333333333)));
                if !(same_center && same_parallels) {
                    continue;
                }
                if let Some(code) = epsg_candidate {
                    projected.authority = Some(code);
                    epsg_candidate = None;
                    break;
                }
                if candidate.reverse_standard_parallels {
                    let mut swapped = *parameters;
                    swapped.swap(2, 3);
                    projected.method = projection_method(3, &swapped);
                }
                if candidate.epsg_code == 0 {
                    break;
                }
                epsg_candidate = Some(candidate.epsg_code);
            }
        }
        if let Some((name, metres)) = target_linear_unit(info.units_id) {
            projected.unit = format!("UNIT[\"{name}\",{metres}]");
            // gdal's SetTargetLinearUnits drops the authority of the projected crs
            projected.authority = None;
        }
        // proj.db lacks some of the table's codes, such as 26788 and 42101, and gdal then keeps the built crs
        if let Some(code) = epsg_candidate
            && epsg::metadata(code).is_some()
        {
            return Crs::from_code_or_replacement(CrsCode::Epsg(code))
                .map(Some)
                .map_err(|e| e.to_string());
        }
        if let Some(code) = geographic_override {
            projected.geographic = epsg_geographic_wkt(code)?;
        }
        projected.render()
    };
    let crs = iso19111::Crs::from_wkt(&wkt).map_err(|e| format!("{wkt}: {e}"))?;
    // gdal labels some crss it builds with an epsg code of another definition, such as an lcc in metres with 2225
    let labelled_with_its_own_code = epsg_identifier(&crs).filter(|code| {
        create_coordinate_reference_system(*code)
            .is_ok_and(|epsg| crs.is_equivalent_to(&epsg, iso19111::Criterion::Equivalent))
    });
    match labelled_with_its_own_code {
        Some(code) => Crs::from_epsg(code),
        None => Crs::without_epsg(&crs),
    }
    .map(Some)
    .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use projicio_core::iso19111::crs::Criterion;

    fn read(coordsys: &str) -> Crs {
        let info = projection_info_from_coordsys(coordsys).unwrap();
        crs_from_projection_info(&info).unwrap().unwrap()
    }

    fn assert_matches_gdal(coordsys: &str, gdal_wkt: &str, name: &str, datum: &str) -> Crs {
        let crs = read(coordsys);
        let mine = crs.projicio().unwrap();
        let gdal = iso19111::Crs::from_wkt(gdal_wkt).unwrap();
        assert!(
            mine.is_equivalent_to(&gdal, Criterion::Equivalent),
            "{coordsys}"
        );
        let source = match &mine {
            iso19111::Crs::Bound(bound) => &*bound.source_crs,
            other => other,
        };
        assert_eq!(source.name(), name);
        let geographic = mine.extract_geographic_crs().unwrap();
        assert_eq!(geographic.datum().as_reference_frame().name, datum);
        crs
    }

    fn epsg_identifier(crs: &Crs) -> Option<u32> {
        crate::caps::epsg_identifier(&crs.projicio().unwrap())
    }

    #[test]
    fn reads_the_coordsys_fields_as_gdal_does() {
        let info = projection_info_from_coordsys(
            r#"CoordSys Earth Projection 1008, 9999, 42, 1, 2, 3, -4, -5, -6, 7, 0, "survey ft", 15, 0, 0.9996, 500000, 0 Bounds (0, 0) (1, 1)"#,
        )
        .unwrap();
        assert_eq!(info.projection_id, 8);
        assert_eq!(info.ellipsoid_id, 42);
        assert_eq!(info.datum_id, 0);
        assert_eq!(info.datum_shift, [1.0, 2.0, 3.0]);
        assert_eq!(info.datum_parameters, [-4.0, -5.0, -6.0, 7.0, 0.0]);
        assert_eq!(info.units_id, 8);
        assert_eq!(
            info.projection_parameters,
            [15.0, 0.0, 0.9996, 500000.0, 0.0, 0.0, 0.0]
        );

        let known = projection_info_from_coordsys("Earth Projection 1, 74").unwrap();
        assert_eq!((known.datum_id, known.ellipsoid_id), (74, 0));
        assert!(projection_info_from_coordsys("NonEarth").is_err());
    }

    #[test]
    fn reads_latitude_longitude() {
        let wgs84 = assert_matches_gdal(
            "Earth Projection 1, 104",
            r#"GEOGCS["unnamed",DATUM["WGS_1984",SPHEROID["WGS 84",6378137,298.257223563]],PRIMEM["Greenwich",0],UNIT["degree",0.0174532925199433,AUTHORITY["EPSG","9122"]],AXIS["Latitude",NORTH],AXIS["Longitude",EAST]]"#,
            "unnamed",
            "World Geodetic System 1984",
        );
        assert_eq!(wgs84.epsg(), None);
        assert_matches_gdal(
            "Earth Projection 1, 74",
            r#"GEOGCS["unnamed",DATUM["North_American_Datum_1983",SPHEROID["GRS 80",6378137,298.257222101]],PRIMEM["Greenwich",0],UNIT["degree",0.0174532925199433,AUTHORITY["EPSG","9122"]],AXIS["Latitude",NORTH],AXIS["Longitude",EAST]]"#,
            "unnamed",
            "North American Datum 1983",
        );
        assert_matches_gdal(
            "Earth Projection 1, 80",
            r#"GEOGCS["unnamed",DATUM["Pico_de_las_Nieves_1984",SPHEROID["International 1924",6378388,297]],PRIMEM["Greenwich",0],UNIT["degree",0.0174532925199433,AUTHORITY["EPSG","9122"]],AXIS["Latitude",NORTH],AXIS["Longitude",EAST]]"#,
            "unnamed",
            "Pico de las Nieves 1984",
        );
    }

    #[test]
    fn reads_transverse_mercator() {
        assert_matches_gdal(
            r#"Earth Projection 8, 104, "m", 9, 0, 0.9996, 500000, 0"#,
            r#"PROJCS["unnamed",GEOGCS["unnamed",DATUM["WGS_1984",SPHEROID["WGS 84",6378137,298.257223563]],PRIMEM["Greenwich",0],UNIT["degree",0.0174532925199433,AUTHORITY["EPSG","9122"]]],PROJECTION["Transverse_Mercator"],PARAMETER["latitude_of_origin",0],PARAMETER["central_meridian",9],PARAMETER["scale_factor",0.9996],PARAMETER["false_easting",500000],PARAMETER["false_northing",0],UNIT["metre",1,AUTHORITY["EPSG","9001"]],AXIS["Easting",EAST],AXIS["Northing",NORTH]]"#,
            "unnamed",
            "World Geodetic System 1984",
        );
    }

    #[test]
    fn reads_lambert_93_with_its_names_and_code() {
        let crs = assert_matches_gdal(
            r#"Earth Projection 3, 33, "m", 3, 46.5, 44, 49, 700000, 6600000"#,
            r#"PROJCS["RGF93 / Lambert-93",GEOGCS["RGF93",DATUM["Reseau_Geodesique_Francais_1993_v1",SPHEROID["GRS 80",6378137,298.257222101],AUTHORITY["EPSG","6171"]],PRIMEM["Greenwich",0],UNIT["degree",0.0174532925199433,AUTHORITY["EPSG","9122"]]],PROJECTION["Lambert_Conformal_Conic_2SP"],PARAMETER["latitude_of_origin",46.5],PARAMETER["central_meridian",3],PARAMETER["standard_parallel_1",49],PARAMETER["standard_parallel_2",44],PARAMETER["false_easting",700000],PARAMETER["false_northing",6600000],UNIT["metre",1,AUTHORITY["EPSG","9001"]],AXIS["Easting",EAST],AXIS["Northing",NORTH],AUTHORITY["EPSG","2154"]]"#,
            "ETRS89-FRA [RGF93 v1] / Lambert-93",
            "Reseau Geodesique Francais 1993 v1",
        );
        assert_eq!(crs.epsg(), Some(2154));
    }

    #[test]
    fn reads_an_lcc_epsg_candidate_from_epsg() {
        let crs = read(
            r#"Earth Projection 3, 62, "survey ft", -122, 39.3333333333, 40, 41.6666666667, 1640416.667, 0"#,
        );
        assert_eq!(crs.epsg(), Some(26741));
    }

    #[test]
    fn labels_an_lcc_matching_two_table_rows_with_the_code() {
        let metres = read(
            r#"Earth Projection 3, 74, "m", -84.25, 37.5, 37.9666666667, 38.9666666667, 500000, 0"#,
        );
        assert_eq!(metres.epsg(), None);
        assert_eq!(epsg_identifier(&metres), Some(2246));
        let feet = read(
            r#"Earth Projection 3, 74, "survey ft", -84.25, 37.5, 37.9666666667, 38.9666666667, 1640416.667, 0"#,
        );
        assert_eq!(epsg_identifier(&feet), None);
    }

    #[test]
    fn switches_an_lcc_with_equal_parallels_to_one_standard_parallel() {
        let crs = read(r#"Earth Projection 3, 104, "m", 10, 45, 45, 45, 1000, 2000"#);
        let iso19111::Crs::Projected(projected) = crs.projicio().unwrap() else {
            panic!("projected crs expected");
        };
        assert_eq!(
            projected.conversion.method.name,
            "Lambert Conic Conformal (1SP)"
        );
    }

    #[test]
    fn reads_custom_datums_with_towgs84() {
        assert_matches_gdal(
            "Earth Projection 1, 999, 4, 1, 2, 3",
            r#"GEOGCS["unnamed",DATUM["MIF 999,4,1,2,3",SPHEROID["International 1924",6378388,297],TOWGS84[1,2,3,0,0,0,0]],PRIMEM["Greenwich",0],UNIT["degree",0.0174532925199433,AUTHORITY["EPSG","9122"]],AXIS["Latitude",NORTH],AXIS["Longitude",EAST]]"#,
            "unnamed",
            "MIF 999,4,1,2,3",
        );
        assert_matches_gdal(
            "Earth Projection 1, 9999, 30, -168, -60, 321, 1, -2, 0, 3, 2.337229166667",
            r#"GEOGCS["unnamed",DATUM["MIF 9999,30,-168,-60,321,1,-2,0,3,2.337229166667",SPHEROID["Clarke 1880 (modified for IGN)",6378249.2,293.4660213],TOWGS84[-168,-60,321,-1,2,0,3]],PRIMEM["Paris",2.337229166667],UNIT["degree",0.0174532925199433,AUTHORITY["EPSG","9122"]],AXIS["Latitude",NORTH],AXIS["Longitude",EAST]]"#,
            "unnamed",
            "MIF 9999,30,-168,-60,321,1,-2,0,3,2.337229166667",
        );
    }

    #[test]
    fn reads_google_mercator() {
        assert_matches_gdal(
            r#"Earth Projection 10, 157, "m", 0"#,
            r#"PROJCS["WGS 84 / Pseudo-Mercator",GEOGCS["WGS 84",DATUM["WGS_1984",SPHEROID["WGS 84",6378137,298.257223563,AUTHORITY["EPSG","7030"]],AUTHORITY["EPSG","6326"]],PRIMEM["Greenwich",0,AUTHORITY["EPSG","8901"]],UNIT["degree",0.0174532925199433,AUTHORITY["EPSG","9122"]],AUTHORITY["EPSG","4326"]],PROJECTION["Mercator_1SP"],PARAMETER["central_meridian",0],PARAMETER["scale_factor",1],PARAMETER["false_easting",0],PARAMETER["false_northing",0],UNIT["metre",1,AUTHORITY["EPSG","9001"]],AXIS["Easting",EAST],AXIS["Northing",NORTH],EXTENSION["PROJ4","+proj=merc +a=6378137 +b=6378137 +lat_ts=0 +lon_0=0 +x_0=0 +y_0=0 +k=1 +units=m +nadgrids=@null +wktext +no_defs"]]"#,
            "WGS 84 / Pseudo-Mercator",
            "World Geodetic System 1984",
        );
    }

    #[test]
    fn reads_krovak_and_swiss_oblique_mercator() {
        assert_matches_gdal(
            r#"Earth Projection 32, 1020, "m", 24.8333333333, 59.75756666, 78.5, 30.28813972, 0, 0"#,
            r#"PROJCS["unnamed",GEOGCS["unnamed",DATUM["S-JTSK with Ferro prime meridian",SPHEROID["Bessel 1841",6377397.155,299.1528128]],PRIMEM["non-Greenwich",-17.666666666667],UNIT["degree",0.0174532925199433,AUTHORITY["EPSG","9122"]]],PROJECTION["Krovak"],PARAMETER["latitude_of_center",59.75756666],PARAMETER["longitude_of_center",24.8333333333],PARAMETER["azimuth",30.28813972],PARAMETER["pseudo_standard_parallel_1",78.5],PARAMETER["scale_factor",1],PARAMETER["false_easting",0],PARAMETER["false_northing",0],UNIT["metre",1,AUTHORITY["EPSG","9001"]],AXIS["Easting",EAST],AXIS["Northing",NORTH]]"#,
            "unnamed",
            "S-JTSK with Ferro prime meridian",
        );
        assert_matches_gdal(
            r#"Earth Projection 25, 1003, "m", 7.4395833333, 46.9524055555, 600000, 200000"#,
            r#"PROJCS["unnamed",GEOGCS["unnamed",DATUM["Switzerland_CH_1903",SPHEROID["Bessel 1841",6377397.155,299.1528128]],PRIMEM["Greenwich",0],UNIT["degree",0.0174532925199433,AUTHORITY["EPSG","9122"]]],PROJECTION["Hotine_Oblique_Mercator_Azimuth_Center"],PARAMETER["latitude_of_center",46.9524055555],PARAMETER["longitude_of_center",7.4395833333],PARAMETER["azimuth",90],PARAMETER["rectified_grid_angle",90],PARAMETER["scale_factor",1],PARAMETER["false_easting",600000],PARAMETER["false_northing",200000],UNIT["metre",1,AUTHORITY["EPSG","9001"]],AXIS["Easting",EAST],AXIS["Northing",NORTH]]"#,
            "unnamed",
            "Switzerland_CH_1903",
        );
    }

    #[test]
    fn reads_philippine_reference_system_1992_from_epsg() {
        let crs = read("Earth Projection 1, 1031");
        assert_eq!(epsg_identifier(&crs), Some(4683));
        assert_eq!(crs.projicio().unwrap().name(), "PRS92");
    }

    #[test]
    fn reads_nonearth_without_a_crs() {
        let info =
            projection_info_from_coordsys(r#"NonEarth Units "m" Bounds (0, 0) (10, 10)"#).unwrap();
        assert!(crs_from_projection_info(&info).unwrap().is_none());
    }
}
