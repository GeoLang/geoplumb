use std::collections::{BTreeMap, HashSet};
use std::sync::LazyLock;

use geoplumb::elements::BandMath;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImageBand {
    Blue,
    Green,
    Red,
    Nir,
    Swir1,
    Swir2,
    Thermal,
    Vv,
    Vh,
}

impl ImageBand {
    fn name(self) -> &'static str {
        match self {
            ImageBand::Blue => "blue",
            ImageBand::Green => "green",
            ImageBand::Red => "red",
            ImageBand::Nir => "nir",
            ImageBand::Swir1 => "swir1",
            ImageBand::Swir2 => "swir2",
            ImageBand::Thermal => "thermal",
            ImageBand::Vv => "vv",
            ImageBand::Vh => "vh",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImageMeasure {
    pub kind: String,
    pub title: String,
    pub description: String,
    pub formula: String,
    pub bands: Vec<ImageBand>,
    pub unit: Option<String>,
    pub value_range: Option<[f64; 2]>,
    pub least_change: Option<f64>,
    pub source: Option<String>,
}

impl ImageMeasure {
    // band math names bands by their position, b0 is the first
    pub(super) fn band_math(&self) -> Result<BandMath, String> {
        let formula = self
            .bands
            .iter()
            .enumerate()
            .fold(self.formula.clone(), |formula, (index, band)| {
                formula.replace(band.name(), &format!("b{index}"))
            });
        BandMath::new(&formula).map_err(|error| format!("{}: {error}", self.kind))
    }
}

static MEASURES: LazyLock<Vec<ImageMeasure>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("image_measures.json"))
        .expect("the list of measures in the program is readable")
});

pub fn image_measures() -> &'static [ImageMeasure] {
    &MEASURES
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum ClearCells {
    Values {
        asset: String,
        values: Vec<u32>,
    },
    Bits {
        asset: String,
        bits_not_set: Vec<u8>,
    },
}

impl ClearCells {
    pub(super) fn asset(&self) -> &str {
        match self {
            ClearCells::Values { asset, .. } | ClearCells::Bits { asset, .. } => asset,
        }
    }

    pub(super) fn is_clear(&self, code: f64) -> bool {
        if !(0.0..=f64::from(u32::MAX)).contains(&code) {
            return false;
        }
        let code = code as u32;
        match self {
            ClearCells::Values { values, .. } => values.contains(&code),
            ClearCells::Bits { bits_not_set, .. } => {
                bits_not_set.iter().all(|bit| code & (1 << bit) == 0)
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DownloadToken {
    pub url: String,
    pub storage_host: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImageCollection {
    pub id: String,
    pub title: String,
    pub credit: String,
    pub api: String,
    pub collection: String,
    pub cell_size_metres: f64,
    pub bands: BTreeMap<ImageBand, String>,
    // radar images have no clouds
    pub clear_cells: Option<ClearCells>,
    pub offset_already_applied: Option<String>,
    // the files have reflectance or power itself, and the items no scale and offset
    #[serde(default)]
    pub cells_are_values: bool,
    // the archive takes a CQL2 filter, so one search finds the images of several periods
    #[serde(default)]
    pub filters_by_cql2: bool,
    pub token: Option<DownloadToken>,
    pub note_for_trends: Option<String>,
}

impl ImageCollection {
    pub fn has_bands_of(&self, measure: &ImageMeasure) -> bool {
        measure
            .bands
            .iter()
            .all(|band| self.bands.contains_key(band))
    }
}

#[derive(Debug, Clone, Default)]
pub struct ImageCollections(Vec<ImageCollection>);

impl ImageCollections {
    pub fn built_in() -> ImageCollections {
        ImageCollections::parse(include_str!("image_collections.json"))
            .expect("the list of image collections in the program is readable")
    }

    pub fn parse(json: &str) -> Result<ImageCollections, String> {
        let collections: Vec<ImageCollection> =
            serde_json::from_str(json).map_err(|error| error.to_string())?;
        let mut ids = HashSet::new();
        for collection in &collections {
            let id = &collection.id;
            if !ids.insert(id) {
                return Err(format!("two collections have the id {id}"));
            }
            if !collection.api.starts_with("https://") && !collection.api.starts_with("http://") {
                return Err(format!("the api of {id} is not an http url"));
            }
            if !(collection.cell_size_metres.is_finite() && collection.cell_size_metres > 0.0) {
                return Err(format!("the cell_size_metres of {id} is not above 0"));
            }
            if let Some(ClearCells::Bits { bits_not_set, .. }) = &collection.clear_cells
                && bits_not_set.iter().any(|bit| *bit > 31)
            {
                return Err(format!("the bits of {id} go from 0 to 31"));
            }
        }
        Ok(ImageCollections(collections))
    }

    pub fn all(&self) -> &[ImageCollection] {
        &self.0
    }

    pub(super) fn with_id(&self, id: &str) -> Result<&ImageCollection, String> {
        self.0
            .iter()
            .find(|collection| collection.id == id)
            .ok_or_else(|| {
                let ids: Vec<&str> = self.0.iter().map(|known| known.id.as_str()).collect();
                match ids.is_empty() {
                    true => "this server has no satellite images set up".to_string(),
                    false => format!("there is no collection {id}, only {}", ids.join(" and ")),
                }
            })
    }
}

pub(super) fn measure_of(kind: &str) -> Result<&'static ImageMeasure, String> {
    image_measures()
        .iter()
        .find(|measure| measure.kind == kind)
        .ok_or_else(|| {
            let kinds: Vec<&str> = image_measures().iter().map(|m| m.kind.as_str()).collect();
            format!("there is no measure {kind}, only {}", kinds.join(", "))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_measure_gives_the_value_worked_out_by_hand() {
        // blue, green, red, nir, swir1, swir2, thermal, vv and vh of one cell
        let cell = [0.03, 0.06, 0.05, 0.45, 0.25, 0.15, 300.0, 0.01, 0.001];
        for (kind, expected) in [
            ("ndvi", 0.8),
            // 2.5 * 0.4 / (0.45 + 0.3 - 0.225 + 1)
            ("evi", 1.0 / 1.525),
            ("ndwi", -0.39 / 0.51),
            ("nbr", 0.5),
            ("ndmi", 0.2 / 0.7),
            ("ndbi", -0.2 / 0.7),
            ("ground_temperature", 26.85),
            ("swir2", 0.15),
            // decibels
            ("vv", -20.0),
            ("vh", -30.0),
        ] {
            let measure = measure_of(kind).unwrap();
            let bands: Vec<f64> = measure
                .bands
                .iter()
                .map(|band| cell[*band as usize])
                .collect();
            let value = measure.band_math().unwrap().value(&bands);
            assert!((value - expected).abs() < 1e-12, "{kind}: {value}");
        }
    }

    #[test]
    fn every_measure_reads_the_bands_it_lists_and_an_index_has_a_source() {
        let collections = ImageCollections::built_in();
        for measure in image_measures() {
            let formula = measure.band_math().unwrap();
            assert_eq!(
                formula.bands_read(),
                measure.bands.len(),
                "{}",
                measure.kind
            );
            let is_plain_band = measure.formula == measure.kind;
            assert_eq!(measure.source.is_none(), is_plain_band, "{}", measure.kind);
            let mut collections = collections.all().iter();
            assert!(collections.any(|collection| collection.has_bands_of(measure)));
        }
    }

    #[test]
    fn clouds_and_their_shadows_are_not_clear() {
        let collections = ImageCollections::built_in();
        let clear_cells = |id| {
            collections
                .with_id(id)
                .unwrap()
                .clear_cells
                .as_ref()
                .unwrap()
        };
        let sentinel = clear_cells("sentinel-2");
        let codes = |clear: bool| -> Vec<u32> {
            let codes = 0..12;
            codes
                .filter(|code| sentinel.is_clear(f64::from(*code)) == clear)
                .collect()
        };
        assert_eq!(codes(true), [2, 4, 5, 6, 7, 11]);
        assert_eq!(codes(false), [0, 1, 3, 8, 9, 10]);

        let landsat = clear_cells("landsat");
        // USGS's values for clear land, water and snow, then fill, cloud, cloud shadow, dilated cloud and cirrus
        for clear in [21824.0, 21952.0, 30048.0] {
            assert!(landsat.is_clear(clear), "{clear}");
        }
        for unclear in [1.0, 22280.0, 23888.0, 21826.0, 54596.0, f64::NAN] {
            assert!(!landsat.is_clear(unclear), "{unclear}");
        }
    }
}
