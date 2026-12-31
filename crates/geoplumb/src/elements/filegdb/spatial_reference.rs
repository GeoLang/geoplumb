use projicio_core::iso19111::authority_factory::create_coordinate_reference_system;
use projicio_core::iso19111::{self, CompoundCrs};

use geoplumb_filegdb::{LARGEST_EPSG_CODE, StoredSpatialReference};

use crate::caps::esri_wkt_match;

// gdal's OpenFileGDB BuildSRS takes only a FindBestMatch at confidence 100
const OPENFILEGDB_MATCH_CONFIDENCE: u8 = 100;

fn crs_from_codes(latest_code: i64, code: i64) -> Option<iso19111::Crs> {
    // gdal's ImportFromCode tries LatestWKID first and skips a code it cannot import
    [latest_code, code]
        .into_iter()
        .filter(|&code| code > 0)
        .find_map(|code| match u32::try_from(code) {
            Ok(epsg_code) if code <= LARGEST_EPSG_CODE => {
                create_coordinate_reference_system(epsg_code).ok()
            }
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

pub(super) fn spatial_reference(
    stored: &StoredSpatialReference,
) -> crate::error::Result<Option<iso19111::Crs>> {
    // gdal's OGROpenFileGDBDataSource::BuildSRS from a GDB_Items definition
    let wkt = stored.wkt.as_deref();
    let mut built = None;
    let mut is_compound = false;
    if stored.wkid > 0 || stored.latest_wkid > 0 {
        built = crs_from_codes(stored.latest_wkid, stored.wkid);
        if let Some(horizontal) = &built
            && (stored.vertical_wkid > 0 || stored.latest_vertical_wkid > 0)
        {
            if let Some(joined) = crs_from_codes(stored.latest_vertical_wkid, stored.vertical_wkid)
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
            Ok(Some(esri_wkt_match(wkt, OPENFILEGDB_MATCH_CONFIDENCE)?))
        }
        _ => Ok(built),
    }
}
