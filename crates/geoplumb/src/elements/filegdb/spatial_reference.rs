use projicio_core::iso19111::authority_factory::create_coordinate_reference_system;
use projicio_core::iso19111::{self, CompoundCrs};

use super::super::ogr_text::gdal_atoll;
use super::super::xml::Element;
use crate::caps::esri_wkt_match;

// gdal's OpenFileGDB BuildSRS takes only a FindBestMatch at confidence 100
const OPENFILEGDB_MATCH_CONFIDENCE: u8 = 100;

fn crs_from_codes(latest_code: i64, code: i64) -> Option<iso19111::Crs> {
    // gdal's ImportFromCode tries LatestWKID first, reads codes past 32767 as ESRI ones and quietly skips a code it cannot import
    [latest_code, code]
        .into_iter()
        .filter(|&code| code > 0)
        .find_map(|code| match u32::try_from(code) {
            Ok(code) if code <= 32767 => create_coordinate_reference_system(code).ok(),
            _ => iso19111::Crs::from_user_input(&format!("ESRI:{code}")).ok(),
        })
}

fn compound(horizontal: &iso19111::Crs, vertical: iso19111::Crs) -> Option<iso19111::Crs> {
    // gdal's SetCompoundCS takes a projected or geographic crs over a vertical one
    let fits = matches!(
        horizontal,
        iso19111::Crs::Geographic(_) | iso19111::Crs::Projected(_)
    ) && matches!(vertical, iso19111::Crs::Vertical(_));
    fits.then(|| {
        iso19111::Crs::Compound(CompoundCrs {
            name: format!("{} + {}", horizontal.name(), vertical.name()),
            identifiers: Vec::new(),
            remarks: String::new(),
            domains: Vec::new(),
            components: vec![horizontal.clone(), vertical],
        })
    })
}

pub(super) fn wkt_spatial_reference(wkt: &str) -> crate::error::Result<iso19111::Crs> {
    esri_wkt_match(wkt, OPENFILEGDB_MATCH_CONFIDENCE)
}

pub(super) fn definition_spatial_reference(
    info: &Element,
) -> crate::error::Result<Option<iso19111::Crs>> {
    // gdal's OGROpenFileGDBDataSource::BuildSRS from a GDB_Items definition
    let reference = info.child("SpatialReference");
    let value = |name: &str| reference.and_then(|reference| reference.child(name));
    let code = |name: &str| value(name).map_or(0, |value| gdal_atoll(&value.text));
    let wkt = value("WKT")
        .map(|wkt| wkt.text.as_str())
        .filter(|wkt| !wkt.is_empty() && !wkt.starts_with('{'));
    let (wkid, latest_wkid) = (code("WKID"), code("LatestWKID"));
    let mut built = None;
    let mut is_compound = false;
    if wkid > 0 || latest_wkid > 0 {
        built = crs_from_codes(latest_wkid, wkid);
        let (vcs_wkid, latest_vcs_wkid) = (code("VCSWKID"), code("LatestVCSWKID"));
        if let Some(horizontal) = &built
            && (vcs_wkid > 0 || latest_vcs_wkid > 0)
        {
            if let Some(joined) = crs_from_codes(latest_vcs_wkid, vcs_wkid)
                .and_then(|vertical| compound(horizontal, vertical))
            {
                built = Some(joined);
                is_compound = true;
            }
            if !is_compound && wkt.is_none() {
                built = None;
            }
        }
    }
    match wkt {
        Some(wkt) if built.is_none() || (wkt.contains("VERTCS") && !is_compound) => {
            Ok(Some(wkt_spatial_reference(wkt)?))
        }
        _ => Ok(built),
    }
}
