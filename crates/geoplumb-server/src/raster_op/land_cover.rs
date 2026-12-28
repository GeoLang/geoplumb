use schemars::JsonSchema;
use serde::Deserialize;

use crate::config::ClassValue;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
pub(super) enum SoilGroup {
    A,
    B,
    C,
    D,
}

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(title = "Class", description = "")]
pub(super) struct ClassCurveNumbers {
    #[schemars(title = "Class")]
    pub(super) class: f64,
    #[schemars(title = "Soil A", range(min = 1.0, max = 100.0))]
    pub(super) a: f64,
    #[schemars(title = "Soil B", range(min = 1.0, max = 100.0))]
    pub(super) b: f64,
    #[schemars(title = "Soil C", range(min = 1.0, max = 100.0))]
    pub(super) c: f64,
    #[schemars(title = "Soil D", range(min = 1.0, max = 100.0))]
    pub(super) d: f64,
}

impl ClassCurveNumbers {
    const fn new(class: f64, [a, b, c, d]: [f64; 4]) -> ClassCurveNumbers {
        ClassCurveNumbers { class, a, b, c, d }
    }

    fn of(&self, soil: SoilGroup) -> ClassValue {
        ClassValue {
            class: self.class,
            value: match soil {
                SoilGroup::A => self.a,
                SoilGroup::B => self.b,
                SoilGroup::C => self.c,
                SoilGroup::D => self.d,
            },
        }
    }
}

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(title = "Class", description = "")]
pub(super) struct ClassRoughness {
    #[schemars(title = "Class")]
    pub(super) class: f64,
    #[schemars(title = "Roughness", range(min = 0.01, max = 1.0))]
    pub(super) roughness: f64,
}

const TREE_COVER: f64 = 10.0;
const SHRUBLAND: f64 = 20.0;
const GRASSLAND: f64 = 30.0;
const CROPLAND: f64 = 40.0;
const BUILT_UP: f64 = 50.0;
const BARE_OR_SPARSE: f64 = 60.0;
const WATER: f64 = 80.0;

// rows of tables 9-1 and 9-5 of the nrcs national engineering handbook 630 for the classes of esa worldcover
const WORLD_COVER_CURVE_NUMBERS: [ClassCurveNumbers; 7] = [
    // woods, fair
    ClassCurveNumbers::new(TREE_COVER, [36.0, 60.0, 73.0, 79.0]),
    // brush, fair
    ClassCurveNumbers::new(SHRUBLAND, [35.0, 56.0, 70.0, 77.0]),
    // pasture, grassland or range, fair
    ClassCurveNumbers::new(GRASSLAND, [49.0, 69.0, 79.0, 84.0]),
    // row crops, straight row, good
    ClassCurveNumbers::new(CROPLAND, [67.0, 78.0, 85.0, 89.0]),
    // commercial and business, 85 percent impervious
    ClassCurveNumbers::new(BUILT_UP, [89.0, 92.0, 94.0, 95.0]),
    // fallow, bare soil
    ClassCurveNumbers::new(BARE_OR_SPARSE, [77.0, 86.0, 91.0, 94.0]),
    // the handbook gives water surfaces 98
    ClassCurveNumbers::new(WATER, [98.0; 4]),
];

// normal values of chow 1959, table 5-6
const WORLD_COVER_ROUGHNESS: [ClassValue; 7] = [
    // heavy stand of timber
    ClassValue::new(TREE_COVER, 0.1),
    // light brush and trees, in summer
    ClassValue::new(SHRUBLAND, 0.06),
    // pasture, high grass
    ClassValue::new(GRASSLAND, 0.035),
    // mature row crops
    ClassValue::new(CROPLAND, 0.035),
    // rough asphalt
    ClassValue::new(BUILT_UP, 0.016),
    // cultivated ground, no crop
    ClassValue::new(BARE_OR_SPARSE, 0.03),
    // clean, straight stream
    ClassValue::new(WATER, 0.03),
];

pub(super) fn curve_numbers(own_table: &[ClassCurveNumbers], soil: SoilGroup) -> Vec<ClassValue> {
    let table = match own_table {
        [] => &WORLD_COVER_CURVE_NUMBERS,
        own_table => own_table,
    };
    table.iter().map(|row| row.of(soil)).collect()
}

pub(super) fn roughnesses(own_table: &[ClassRoughness]) -> Vec<ClassValue> {
    match own_table {
        [] => WORLD_COVER_ROUGHNESS.to_vec(),
        own_table => own_table
            .iter()
            .map(|row| ClassValue::new(row.class, row.roughness))
            .collect(),
    }
}
