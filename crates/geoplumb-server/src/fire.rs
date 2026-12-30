use std::collections::HashMap;

use geoplumb::caps::{Dtype, ValueKind};
use geoplumb::elements::{
    CheckedFuelClasses, FireArrivalTime, FirePath, FireSearch, FireSpreadRate, FuelClasses,
    StackedBands,
};
use geoplumb::{Bbox, Crs, Graph, NodeId};
use schemars::JsonSchema;
use serde::Deserialize;
use terrano_core::{ClassFuel, FireWeather, FuelMoisture, fuel_model_codes};
use topoi_core::geojson::FeatureGeometry;

use crate::config::LonLat;
use crate::projected_point;
use crate::raster_op::Outline;

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(title = "Class", description = "")]
pub struct ClassFuelModel {
    #[schemars(title = "Class")]
    class: f64,
    #[schemars(title = "Number of the fuel model", range(min = 1.0, max = 204.0))]
    fuel_model: f64,
}

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(title = "Class", description = "")]
pub struct ClassWind {
    #[schemars(title = "Class")]
    class: f64,
    #[schemars(title = "Share of the wind", range(min = 1.0, max = 100.0), extend("x-unit" = "%"))]
    percent: f64,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct FireConditions {
    #[schemars(title = "Wind 10 m above open ground", range(min = 0.0, max = 100.0), extend("x-unit" = "km/h"))]
    wind_kmh: f64,
    #[schemars(title = "Direction the wind comes from", range(min = 0.0, max = 360.0), extend("x-unit" = "°"))]
    wind_from: f64,
    #[serde(default)]
    #[schemars(with = "f64", title = "Share of that wind at the flames, for all classes alike. Leave empty where grass or shrubs are part of the area", range(min = 1.0, max = 100.0), extend("x-unit" = "%"))]
    wind_at_flames_percent: Option<f64>,
    #[serde(default)]
    #[schemars(
        title = "Share of that wind at the flames of single classes, such as forest",
        length(max = 256)
    )]
    wind_at_flames_of_classes: Vec<ClassWind>,
    #[schemars(title = "Moisture of dead grass, leaves and thin twigs", range(min = 1.0, max = 60.0), extend("x-unit" = "%"))]
    dead_moisture_percent: f64,
    #[serde(default = "default_grass_moisture_percent")]
    #[schemars(title = "Moisture of living grass, 30 when all of it is dry", range(min = 30.0, max = 300.0), extend("x-unit" = "%"))]
    grass_moisture_percent: f64,
    #[serde(default = "default_shrub_moisture_percent")]
    #[schemars(title = "Moisture of living shrubs", range(min = 30.0, max = 300.0), extend("x-unit" = "%"))]
    shrub_moisture_percent: f64,
    #[serde(default)]
    #[schemars(
        title = "Fuel model of each class that burns, other classes stop the fire. Leave empty for a map of fuel models",
        length(max = 256)
    )]
    fuel_models: Vec<ClassFuelModel>,
}

fn default_grass_moisture_percent() -> f64 {
    // the live scenario L2 of table 4 in scott and burgan 2005, two thirds cured
    60.0
}

fn default_shrub_moisture_percent() -> f64 {
    90.0
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct FireStart {
    #[serde(default)]
    #[schemars(title = "Places where the fire starts", length(max = 100))]
    starts: Vec<LonLat>,
    #[serde(default)]
    #[schemars(
        with = "Outline",
        title = "Area that burns already",
        length(min = 1, max = 1000)
    )]
    burning_area: Option<Outline>,
}

impl FireConditions {
    pub(crate) fn wind_setting(&self) -> WindSetting {
        match self.wind_at_flames_percent {
            Some(_) => WindSetting::OneShare,
            None if self.wind_at_flames_of_classes.is_empty() => WindSetting::OpenGround,
            None => WindSetting::ByClass,
        }
    }

    pub(crate) fn has_table(&self) -> bool {
        !self.fuel_models.is_empty()
    }

    fn weather(&self) -> FireWeather {
        let thin = self.dead_moisture_percent;
        // table 3 of scott and burgan 2005 has one percent more in each thicker class
        let dead = [thin, thin + 1.0, thin + 2.0].map(|percent| percent / 100.0);
        FireWeather {
            wind_metres_per_second: self.wind_kmh / 3.6,
            wind_from_degrees: self.wind_from,
            moisture: FuelMoisture {
                dead,
                living_grass: self.grass_moisture_percent / 100.0,
                living_shrubs: self.shrub_moisture_percent / 100.0,
            },
        }
    }

    pub(crate) fn fuels(&self) -> Result<Vec<ClassFuel>, String> {
        let known: Vec<f64> = fuel_model_codes().map(f64::from).collect();
        if let Some(ClassFuelModel { class, fuel_model }) = self
            .fuel_models
            .iter()
            .find(|row| !known.contains(&row.fuel_model))
        {
            return Err(format!(
                "class {class} has the fuel model {fuel_model}, and fuel models are 1 to 13, 101 to 109, 121 to 124, 141 to 149, 161 to 165, 181 to 189 and 201 to 204: leave out classes that do not burn"
            ));
        }
        let models: Vec<(f64, f64)> = match self.fuel_models.as_slice() {
            [] => known.into_iter().map(|code| (code, code)).collect(),
            rows => rows.iter().map(|row| (row.class, row.fuel_model)).collect(),
        };
        let mut percent_of_classes = HashMap::new();
        for &ClassWind { class, percent } in &self.wind_at_flames_of_classes {
            if !models.iter().any(|(with_fuel, _)| *with_fuel == class) {
                return Err(format!(
                    "class {class} has a share of the wind and no fuel model"
                ));
            }
            if percent_of_classes
                .insert(class.to_bits(), percent)
                .is_some()
            {
                return Err(format!("class {class} has two shares of the wind"));
            }
        }
        let fuels = models.into_iter().map(|(class, fuel_model)| {
            let percent = percent_of_classes.get(&class.to_bits()).copied();
            let percent = percent.or(self.wind_at_flames_percent);
            ClassFuel {
                class,
                fuel_model,
                share_of_wind_at_flames: percent.map(|percent| percent / 100.0),
            }
        });
        Ok(fuels.collect())
    }
}

pub(crate) enum WindSetting {
    OpenGround,
    OneShare,
    ByClass,
}

pub(crate) enum FireResult {
    SpreadRate,
    ArrivalTime {
        start: FireStart,
        hours: f64,
    },
    Path {
        start: FireStart,
        destination: LonLat,
    },
}

pub(crate) struct FireArea<'a> {
    pub(crate) crs: &'a Crs,
    pub(crate) region: Option<Bbox>,
}

impl FireArea<'_> {
    fn search(&self, conditions: &FireConditions, start: &FireStart) -> Result<FireSearch, String> {
        let region = self.region.ok_or(
            "a fire computes one region as a whole, so the layer needs a work_area = { crs = .., region = [min_x, min_y, max_x, max_y], resolution = .. }",
        )?;
        let starts = start
            .starts
            .iter()
            .map(|point| projected_point(self.crs, *point, "start"));
        let burning_area = match &start.burning_area {
            Some(Outline(shapes)) => shapes
                .geometries_in(self.crs)?
                .into_iter()
                .map(|geometry| match geometry {
                    FeatureGeometry::Polygon(polygon) => polygon,
                    _ => unreachable!("an outline is made of polygons"),
                })
                .collect(),
            None => Vec::new(),
        };
        Ok(FireSearch {
            crs: self.crs.clone(),
            region,
            weather: conditions.weather(),
            fuels: conditions.fuels()?,
            starts: starts.collect::<Result<_, _>>()?,
            burning_area,
        })
    }
}

pub(crate) fn add_fire(
    graph: &mut Graph,
    [heights, classes]: [NodeId; 2],
    area: FireArea<'_>,
    conditions: &FireConditions,
    result: &FireResult,
) -> Result<NodeId, String> {
    let kind = match conditions.has_table() {
        true => FuelClasses::OfATable,
        false => FuelClasses::FuelModels,
    };
    let classes = graph.add_transform(classes, Box::new(CheckedFuelClasses::new(kind)));
    // the nearest class is that of a cell, a mean of two is another class
    let kinds = vec![ValueKind::Continuous, ValueKind::Categorical];
    let stacked = StackedBands::new(kinds, Dtype::F64);
    let node = graph.add_fanin(&[heights, classes], Box::new(stacked));
    Ok(match result {
        FireResult::SpreadRate => {
            let element = FireSpreadRate::new(conditions.weather(), conditions.fuels()?);
            graph.add_transform(node, Box::new(element))
        }
        FireResult::ArrivalTime { start, hours } => {
            let search = area.search(conditions, start)?;
            graph.add_transform(node, Box::new(FireArrivalTime::new(search, *hours)))
        }
        FireResult::Path { start, destination } => {
            let search = area.search(conditions, start)?;
            let destination = projected_point(area.crs, *destination, "destination")?;
            graph.add_transform(node, Box::new(FirePath::new(search, destination)))
        }
    })
}
