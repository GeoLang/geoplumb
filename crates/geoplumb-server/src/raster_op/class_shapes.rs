use std::collections::{BTreeMap, BTreeSet};

use geoplumb::labels::Label;
use geoplumb::{Bbox, Crs};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use topoi_core::geojson::FeatureGeometry;

use super::shapes::Shapes;

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct ClassGeometry {
    #[schemars(length(min = 1, max = 100))]
    class: String,
    #[schemars(with = "serde_json::Map<String, Value>")]
    geometry: Value,
}

// points and areas in longitude and latitude, a later one lies over an earlier one
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(try_from = "Vec<ClassGeometry>")]
#[schemars(extend("x-pick" = "class_features"))]
pub(super) struct ClassShapes(#[schemars(with = "Vec<ClassGeometry>")] pub(super) Shapes);

const CLASS_PROPERTY: &str = "class";

impl TryFrom<Vec<ClassGeometry>> for ClassShapes {
    type Error = String;

    fn try_from(shapes: Vec<ClassGeometry>) -> Result<ClassShapes, String> {
        if shapes.iter().any(|shape| shape.class.trim().is_empty()) {
            return Err("a shape has no class".to_string());
        }
        let shapes = shapes.into_iter().map(|ClassGeometry { class, geometry }| {
            (json!({ CLASS_PROPERTY: class.trim() }), geometry)
        });
        let shapes = Shapes::read(shapes)?;
        let is_point_or_area = |geometry: &FeatureGeometry| {
            matches!(
                geometry,
                FeatureGeometry::Point(_)
                    | FeatureGeometry::MultiPoint(_)
                    | FeatureGeometry::Polygon(_)
                    | FeatureGeometry::MultiPolygon(_)
            )
        };
        if !shapes.geometries().all(is_point_or_area) {
            return Err("a shape with a class is a point or an area, not a line".to_string());
        }
        Ok(ClassShapes(shapes))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClassName {
    pub value: f64,
    pub name: String,
}

fn whole_number(class: &str) -> Option<i32> {
    let number: f64 = class.parse().ok()?;
    let is_code = number.fract() == 0.0 && number.abs() <= f64::from(i32::MAX);
    is_code.then_some(number as i32)
}

pub(super) struct ClassCodes {
    code_of_class: BTreeMap<String, i32>,
}

impl ClassCodes {
    // 255 marks a cell without a value
    const HIGHEST: i32 = 254;

    pub(super) fn of_examples(examples: &ClassShapes) -> Result<ClassCodes, String> {
        let classes: BTreeSet<&str> = examples.classes().collect();
        if classes.len() > ClassCodes::HIGHEST as usize {
            return Err(format!(
                "the column has {} classes, and the most is {}",
                classes.len(),
                ClassCodes::HIGHEST
            ));
        }
        let numbers: Option<Vec<i32>> = classes.iter().map(|class| whole_number(class)).collect();
        let are_codes = |numbers: &Vec<i32>| {
            numbers
                .iter()
                .all(|number| (0..=ClassCodes::HIGHEST).contains(number))
        };
        let codes = numbers
            .filter(are_codes)
            .unwrap_or_else(|| (1..=classes.len() as i32).collect());
        let codes = ClassCodes {
            code_of_class: classes.into_iter().map(str::to_string).zip(codes).collect(),
        };
        let different: BTreeSet<&i32> = codes.code_of_class.values().collect();
        match different.len() {
            0 | 1 => Err(
                "the examples have one class, and a map needs at least two: add examples of the rest, such as a class \"other\""
                    .to_string(),
            ),
            _ => Ok(codes),
        }
    }

    // a class that the map does not have gets a code no raster has
    pub(super) fn of_checks(checks: &ClassShapes, map: &[ClassName]) -> ClassCodes {
        let mut unknown = i32::MIN..;
        let mut code_of = |class: &str| {
            let named = |is_name: &dyn Fn(&str) -> bool| {
                map.iter()
                    .find(|of_map| is_name(of_map.name.trim()))
                    .map(|of_map| of_map.value as i32)
            };
            named(&|name| name == class)
                .or_else(|| named(&|name| name.to_lowercase() == class.to_lowercase()))
                .or_else(|| whole_number(class))
                .unwrap_or_else(|| unknown.next().expect("the shapes are fewer than the codes"))
        };
        let classes: BTreeSet<&str> = checks.classes().collect();
        ClassCodes {
            code_of_class: classes
                .into_iter()
                .map(|class| (class.to_string(), code_of(class)))
                .collect(),
        }
    }

    pub(super) fn code(&self, class: &str) -> i32 {
        self.code_of_class[class]
    }

    pub(super) fn name(&self, code: i32) -> Option<&str> {
        let mut classes = self.code_of_class.iter();
        let (name, _) = classes.find(|(_, of_class)| **of_class == code)?;
        Some(name)
    }

    // without those that are the code
    pub(super) fn names(&self) -> Vec<ClassName> {
        let classes = self.code_of_class.iter();
        classes
            .filter(|(name, code)| whole_number(name) != Some(**code))
            .map(|(name, code)| ClassName {
                value: f64::from(*code),
                name: name.clone(),
            })
            .collect()
    }

    pub(super) fn codes(&self) -> BTreeSet<i32> {
        self.code_of_class.values().copied().collect()
    }
}

impl ClassShapes {
    // of each shape
    pub(super) fn classes(&self) -> impl Iterator<Item = &str> {
        self.0.texts(CLASS_PROPERTY)
    }

    pub(super) fn labels(&self, codes: &ClassCodes, crs: &Crs) -> Result<Vec<Label>, String> {
        let geometries = self.0.geometries_in(crs)?.into_iter();
        Ok(geometries
            .zip(self.classes())
            .map(|(geometry, class)| Label {
                geometry,
                class: codes.code(class),
            })
            .collect())
    }

    pub(super) fn check_touches(&self, area: &Bbox, crs: &Crs) -> Result<(), String> {
        match self.0.extent_in(crs)?.intersects(area) {
            true => Ok(()),
            false => Err("the places with a class do not touch the raster".to_string()),
        }
    }
}
