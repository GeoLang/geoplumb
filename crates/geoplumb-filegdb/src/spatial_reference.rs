use super::numbers::gdal_atoll;
use super::xml::Element;

// gdal reads codes past 32767 as ESRI ones
pub const LARGEST_EPSG_CODE: i64 = 32767;

#[derive(Debug, Clone, PartialEq)]
pub struct StoredSpatialReference {
    pub wkid: i64,
    pub latest_wkid: i64,
    pub vertical_wkid: i64,
    pub latest_vertical_wkid: i64,
    pub wkt: Option<String>,
}

fn known_wkt(wkt: &str) -> Option<String> {
    // esri writes a class id in braces for UnknownCoordinateSystem
    (!wkt.is_empty() && !wkt.starts_with('{')).then(|| wkt.to_string())
}

impl StoredSpatialReference {
    pub(super) fn from_wkt(wkt: &str) -> Option<StoredSpatialReference> {
        Some(StoredSpatialReference {
            wkid: 0,
            latest_wkid: 0,
            vertical_wkid: 0,
            latest_vertical_wkid: 0,
            wkt: Some(known_wkt(wkt)?),
        })
    }
}

pub(super) fn definition_spatial_reference(info: &Element) -> Option<StoredSpatialReference> {
    let reference = info.child("SpatialReference")?;
    let code = |name: &str| {
        reference
            .child(name)
            .map_or(0, |value| gdal_atoll(&value.text))
    };
    let stored = StoredSpatialReference {
        wkid: code("WKID"),
        latest_wkid: code("LatestWKID"),
        vertical_wkid: code("VCSWKID"),
        latest_vertical_wkid: code("LatestVCSWKID"),
        wkt: reference.child("WKT").and_then(|wkt| known_wkt(&wkt.text)),
    };
    (stored.wkid > 0 || stored.latest_wkid > 0 || stored.wkt.is_some()).then_some(stored)
}
