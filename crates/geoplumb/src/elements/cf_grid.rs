use std::collections::BTreeMap;

use projicio_core::iso19111::{self, CfAttributeValue, CfGridMapping};

use crate::caps::Crs;
use crate::error::{Error, Result};
use crate::export::GeoreferencedGrid;

pub(crate) const CF_CONVENTIONS: &str = "CF-1.12";

pub(crate) struct CfAxis {
    pub(crate) name: &'static str,
    pub(crate) standard_name: &'static str,
    pub(crate) units: String,
    pub(crate) coordinates: Vec<f64>,
}

pub(crate) struct CfGrid {
    pub(crate) x: CfAxis,
    pub(crate) y: CfAxis,
    pub(crate) grid_mapping_name: String,
    pub(crate) grid_mapping: BTreeMap<String, CfAttributeValue>,
}

impl CfGrid {
    pub(crate) fn new(georeferenced: &GeoreferencedGrid, crs: &Crs) -> Result<CfGrid> {
        let GeoreferencedGrid { grid, geotransform } = georeferenced;
        let [
            origin_x,
            column_step,
            row_rotation,
            origin_y,
            column_rotation,
            row_step,
        ] = *geotransform;
        if row_rotation != 0.0 || column_rotation != 0.0 {
            return Err(Error::Write(format!(
                "the cells have the rotated geotransform {geotransform:?}, and a cf grid has one x \
                 for each column and one y for each row"
            )));
        }
        let in_cf = |message: String| Error::Write(format!("{crs} in cf attributes: {message}"));
        let projicio_crs = crs.projicio()?;
        let CfGridMapping {
            variable_name,
            mut attributes,
            projection_coordinate_units,
        } = projicio_crs
            .to_cf_grid_mapping()
            .map_err(|e| in_cf(e.to_string()))?;
        let without_bound = match &projicio_crs {
            iso19111::Crs::Bound(bound) => &*bound.source_crs,
            other => other,
        };
        if let iso19111::Crs::Geographic(geographic) = without_bound {
            let unit = &geographic.coordinate_system.axes[0].unit;
            let degree = 1f64.to_radians();
            if (unit.conversion_to_si / degree - 1.0).abs() > 1e-9 {
                return Err(in_cf(format!(
                    "its coordinates are in {}, and cf latitudes and longitudes are in degrees",
                    unit.name
                )));
            }
        }
        // gdal 3.13 reads rows stored from south to north upside down when the file has this attribute
        if row_step < 0.0 {
            attributes.insert(
                "GeoTransform".into(),
                CfAttributeValue::Text(geotransform.map(|number| number.to_string()).join(" ")),
            );
        }
        attributes.insert("spatial_ref".into(), attributes["crs_wkt"].clone());
        let centers = |origin: f64, step: f64, count: usize| {
            (0..count)
                .map(|index| origin + (index as f64 + 0.5) * step)
                .collect()
        };
        let x_coordinates = centers(origin_x, column_step, grid.cols);
        let y_coordinates = centers(origin_y, row_step, grid.rows);
        let (x, y) = match projection_coordinate_units {
            None => (
                CfAxis {
                    name: "lon",
                    standard_name: "longitude",
                    units: "degrees_east".into(),
                    coordinates: x_coordinates,
                },
                CfAxis {
                    name: "lat",
                    standard_name: "latitude",
                    units: "degrees_north".into(),
                    coordinates: y_coordinates,
                },
            ),
            Some(units) => (
                CfAxis {
                    name: "x",
                    standard_name: "projection_x_coordinate",
                    units: units.clone(),
                    coordinates: x_coordinates,
                },
                CfAxis {
                    name: "y",
                    standard_name: "projection_y_coordinate",
                    units,
                    coordinates: y_coordinates,
                },
            ),
        };
        Ok(CfGrid {
            x,
            y,
            grid_mapping_name: variable_name,
            grid_mapping: attributes,
        })
    }
}

pub(crate) fn band_variable_name(band: usize) -> String {
    // gdal's netcdf driver writes these names
    format!("Band{}", band + 1)
}
