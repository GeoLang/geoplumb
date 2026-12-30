use std::collections::{BTreeSet, HashMap};

use crate::bands::RasterBands;
use crate::caps::{
    BandDtypes, BandKinds, Caps, CapsPattern, CapsSet, Constraint, Crs, Dtype, FieldMask,
    RasterPattern, SetField, ValueKind,
};
use crate::chunk::{Chunk, RasterChunk, VectorChunk, VectorFeature};
use crate::element::{InputArea, Transform};
use crate::elements::curve_number::one_band_of;
use crate::elements::hydrology::{
    check_crs_and_region, check_ground_distances, check_ground_scale,
};
use crate::elements::least_cost::{cell_under, check_inside, line_through_centers};
use crate::elements::raster_vector::raster_to_features;
use crate::elements::terrain::{GroundMetres, HALO_CELLS, plan_with_halo};
use crate::error::{Error, Result};
use crate::window::{Bbox, DirtyArea, WindowReq};
use crate::zonal::zone_labels;
use serde_json::Value;
use terrano_core::{
    CellSpacing, ClassFuel, FireWeather, GridCell, LeastCosts, Raster, check_class_fuels,
    fire_arrival_minutes, fire_spread, fuel_model_codes,
};
use topoi_core::geojson::FeatureGeometry;
use topoi_core::{Coord, LineString, Polygon};

const MINUTES_PER_HOUR: f64 = 60.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FuelClasses {
    // the ground of a class that is not in the table does not burn
    OfATable,
    FuelModels,
}

impl FuelClasses {
    fn check(self, classes: &Raster) -> Result<()> {
        // landfire's numbers for ground without fuel, such as water and buildings
        const DOES_NOT_BURN: std::ops::RangeInclusive<i64> = 91..=99;
        const MOST_NAMED: usize = 5;
        if self == FuelClasses::OfATable {
            return Ok(());
        }
        let known: BTreeSet<i64> = fuel_model_codes()
            .map(i64::from)
            .chain(DOES_NOT_BURN)
            .collect();
        let is_known = |class: f64| class.fract() == 0.0 && known.contains(&(class as i64));
        let mut unknown: Vec<f64> = Vec::new();
        for &class in classes.data() {
            if classes.is_nodata(class) || is_known(class) || unknown.contains(&class) {
                continue;
            }
            unknown.push(class);
            if unknown.len() == MOST_NAMED {
                break;
            }
        }
        if unknown.is_empty() {
            return Ok(());
        }
        unknown.sort_by(f64::total_cmp);
        let named: Vec<String> = unknown.iter().map(f64::to_string).collect();
        Err(Error::FireInput(format!(
            "the map of fuel has classes that are not numbers of fuel models, such as {}. Fill in the table fuel_models, \"Fuel model of each class\": one row for each class that burns, also for grass and fields",
            named.join(", ")
        )))
    }
}

pub struct CheckedFuelClasses {
    classes: FuelClasses,
    data_bounds: Option<Bbox>,
}

impl CheckedFuelClasses {
    pub fn new(classes: FuelClasses) -> CheckedFuelClasses {
        CheckedFuelClasses {
            classes,
            data_bounds: None,
        }
    }
}

impl Transform for CheckedFuelClasses {
    fn identity(&self) -> String {
        format!("CheckedFuelClasses {:?}", self.classes)
    }

    fn constraint(&self) -> Constraint {
        Constraint::Identity(one_band_of(ValueKind::Categorical))
    }

    fn configure(&mut self, _input: &Caps, area: InputArea, _output: &Caps) -> Result<()> {
        self.data_bounds = area.data_bounds;
        Ok(())
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(*out)
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let input = input.raster()?.crop_to(&out.bbox);
        self.classes
            .check(&*input.band_within(0, self.data_bounds)?)?;
        Ok(Chunk::Raster(input))
    }
}

fn heights_and_classes(crs: SetField<Crs>) -> CapsSet {
    CapsSet::one(CapsPattern::Raster(RasterPattern {
        bands: SetField::one(2),
        crs,
        ..RasterPattern::default()
    }))
}

fn floats_from(input: CapsSet, bands: u16) -> Constraint {
    Constraint::Derived {
        input,
        passthrough: FieldMask {
            bands: false,
            value_kinds: false,
            dtypes: false,
            masked: false,
            ..FieldMask::ALL
        },
        output: CapsPattern::Raster(RasterPattern {
            bands: SetField::one(bands),
            value_kinds: SetField::one(BandKinds::from(ValueKind::Continuous)),
            dtypes: SetField::one(BandDtypes::from(Dtype::F64)),
            ..RasterPattern::default()
        }),
    }
}

fn check_fire(weather: &FireWeather, fuels: &[ClassFuel]) -> Result<()> {
    weather
        .check()
        .and_then(|()| check_class_fuels(fuels))
        .map_err(|e| Error::InvalidGraph(e.to_string()))
}

pub struct FireSpreadRate {
    weather: FireWeather,
    fuels: Vec<ClassFuel>,
    ground_metres: Option<GroundMetres>,
}

impl FireSpreadRate {
    pub fn new(weather: FireWeather, fuels: Vec<ClassFuel>) -> FireSpreadRate {
        FireSpreadRate {
            weather,
            fuels,
            ground_metres: None,
        }
    }
}

impl Transform for FireSpreadRate {
    fn identity(&self) -> String {
        format!("FireSpreadRate {:?} fuels={:?}", self.weather, self.fuels)
    }

    fn constraint(&self) -> Constraint {
        floats_from(heights_and_classes(SetField::Any), 2)
    }

    fn configure(&mut self, input: &Caps, area: InputArea, _output: &Caps) -> Result<()> {
        self.ground_metres = Some(GroundMetres::of(input.crs(), area.extent)?);
        check_fire(&self.weather, &self.fuels)
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(plan_with_halo(out))
    }

    fn spread(&self, dirty: &Bbox, resolution: f64) -> DirtyArea {
        DirtyArea::Bbox(dirty.expand(HALO_CELLS * resolution))
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let input = input.raster()?;
        let ground = self
            .ground_metres
            .expect("the engine configures every transform before it computes");
        let spacing = CellSpacing {
            x: input.resolution * ground.per_x_unit,
            y: input.resolution * ground.per_y_unit,
        };
        let spread = fire_spread(
            &*input.band_within(0, None)?,
            &*input.band_within(1, None)?,
            &self.fuels,
            spacing,
            &self.weather,
        )?;
        let whole = RasterChunk {
            bands: RasterBands::from_rasters(vec![
                spread.metres_per_minute,
                spread.heading_degrees,
            ])?,
            bbox: input.bbox,
            resolution: input.resolution,
            crs: input.crs.clone(),
        };
        Ok(Chunk::Raster(whole.crop_to(&out.bbox)))
    }
}

#[derive(Debug, Clone)]
pub struct FireSearch {
    pub crs: Crs,
    pub region: Bbox,
    pub weather: FireWeather,
    pub fuels: Vec<ClassFuel>,
    pub starts: Vec<Coord>,
    // burns from the first minute
    pub burning_area: Vec<Polygon>,
}

struct BurntRegion {
    grid: RasterChunk,
    // none where no fuel is left in the cells of an overview
    arrival: Option<LeastCosts>,
}

struct Ground<'a> {
    grid: &'a RasterChunk,
    rates: &'a Raster,
    is_finest: bool,
}

impl Ground<'_> {
    fn cell_at(&self, index: usize) -> GridCell {
        GridCell {
            row: index / self.rates.width(),
            column: index % self.rates.width(),
        }
    }

    fn burns(&self, cell: &GridCell) -> bool {
        let rate = self.rates.get(cell.row, cell.column);
        rate.is_some_and(|rate| rate > 0.0)
    }
}

impl FireSearch {
    fn input(&self) -> CapsSet {
        heights_and_classes(SetField::one(self.crs.clone()))
    }

    fn check(&self, element: &str) -> Result<()> {
        check_crs_and_region(element, &self.crs, &self.region)?;
        check_ground_distances(element, &self.crs)?;
        check_ground_scale(element, &self.crs, &self.region)?;
        check_fire(&self.weather, &self.fuels)?;
        if self.starts.is_empty() && self.burning_area.is_empty() {
            return Err(Error::InvalidGraph(format!(
                "{element} needs a point or an area where the fire starts"
            )));
        }
        self.starts
            .iter()
            .try_for_each(|start| check_inside(&self.region, &self.crs, start, "start"))
    }

    fn starting_cell(&self, ground: &Ground<'_>, start: &Coord) -> Result<Option<GridCell>> {
        let Ground { grid, rates, .. } = ground;
        let cell = cell_under(grid, start);
        if ground.burns(&cell) {
            return Ok(Some(cell));
        }
        if ground.is_finest {
            return Err(Error::FireInput(format!(
                "the start at {}, {} is on ground that does not burn: it has no fuel, fuel too wet to burn or no slope, at {} per pixel",
                start.x, start.y, grid.resolution
            )));
        }
        // the fuel under a start can vanish in the larger cells of an overview
        let distance = |of: &GridCell| {
            let rows = of.row as f64 - cell.row as f64;
            rows.hypot(of.column as f64 - cell.column as f64)
        };
        let all = (0..rates.data().len()).map(|index| ground.cell_at(index));
        Ok(all
            .filter(|cell| ground.burns(cell))
            .min_by(|a, b| distance(a).total_cmp(&distance(b))))
    }

    fn starting_cells(&self, ground: &Ground<'_>) -> Result<Vec<GridCell>> {
        let mut cells = Vec::new();
        for start in &self.starts {
            cells.extend(self.starting_cell(ground, start)?);
        }
        for area in &self.burning_area {
            // a polygon covers cells by their centre, and its outline every cell it crosses
            let outlines = std::iter::once(area.exterior())
                .chain(area.interiors())
                .map(|ring| LineString::new(ring.coords().to_vec()));
            let shapes: Vec<(FeatureGeometry, f64)> = outlines
                .map(FeatureGeometry::LineString)
                .chain([FeatureGeometry::Polygon(area.clone())])
                .map(|geometry| (geometry, 1.0))
                .collect();
            let labels = zone_labels(&shapes, ground.grid);
            let touched: Vec<GridCell> = labels
                .iter()
                .enumerate()
                .filter(|(_, label)| !label.is_nan())
                .map(|(index, _)| ground.cell_at(index))
                .filter(|cell| ground.burns(cell))
                .collect();
            let corners = area.exterior().coords();
            let corner = corners.first().expect("a ring has corners");
            if !touched.is_empty() {
                cells.extend(touched);
            } else if ground.is_finest {
                return Err(Error::FireInput(format!(
                    "the burning area at {}, {} sets nothing on fire: it is outside the area of the run, or its ground has no fuel, fuel too wet to burn or no slope, at {} per pixel",
                    corner.x, corner.y, ground.grid.resolution
                )));
            } else {
                cells.extend(self.starting_cell(ground, corner)?);
            }
        }
        Ok(cells)
    }

    fn run(
        &self,
        out: &WindowReq,
        input: &Chunk,
        finest_resolution: f64,
        longest_hours: f64,
    ) -> Result<BurntRegion> {
        let grid = input.raster()?.crop_to(&out.bbox);
        let mut dem = grid.band_within(0, None)?.into_owned();
        dem.cell_size = grid.resolution * self.crs.metres_per_unit()?;
        let spacing = CellSpacing {
            x: dem.cell_size,
            y: dem.cell_size,
        };
        let spread = fire_spread(
            &dem,
            &*grid.band_within(1, None)?,
            &self.fuels,
            spacing,
            &self.weather,
        )?;
        let starts = self.starting_cells(&Ground {
            grid: &grid,
            rates: &spread.metres_per_minute,
            is_finest: grid.resolution <= finest_resolution,
        })?;
        let longest_minutes = longest_hours * MINUTES_PER_HOUR;
        let arrival = match starts.is_empty() {
            true => None,
            false => Some(fire_arrival_minutes(
                &dem,
                spread,
                &starts,
                longest_minutes,
            )?),
        };
        Ok(BurntRegion { grid, arrival })
    }
}

pub struct FireArrivalTime {
    search: FireSearch,
    longest_hours: f64,
    finest_resolution: f64,
}

impl FireArrivalTime {
    pub fn new(search: FireSearch, longest_hours: f64) -> FireArrivalTime {
        FireArrivalTime {
            search,
            longest_hours,
            finest_resolution: 0.0,
        }
    }
}

impl Transform for FireArrivalTime {
    fn identity(&self) -> String {
        format!(
            "FireArrivalTime {:?} hours={:?}",
            self.search, self.longest_hours
        )
    }

    fn constraint(&self) -> Constraint {
        floats_from(self.search.input(), 1)
    }

    fn configure(&mut self, _input: &Caps, area: InputArea, _output: &Caps) -> Result<()> {
        self.finest_resolution = area.grid.base_resolution;
        if !(self.longest_hours.is_finite() && self.longest_hours > 0.0) {
            return Err(Error::InvalidGraph(format!(
                "fire arrival time needs hours above 0, got {}",
                self.longest_hours
            )));
        }
        self.search.check("fire arrival time")
    }

    fn region(&self) -> Option<Bbox> {
        Some(self.search.region)
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(*out)
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let burnt = self
            .search
            .run(out, input, self.finest_resolution, self.longest_hours)?;
        let (width, height) = (burnt.grid.width(), burnt.grid.height());
        let mut hours = match burnt.arrival {
            Some(arrival) => arrival.into_costs(),
            None => Raster::new(width, height, burnt.grid.resolution, f64::NAN),
        };
        for minutes in hours.data_mut() {
            *minutes /= MINUTES_PER_HOUR;
        }
        hours.cell_size = burnt.grid.resolution;
        Ok(Chunk::Raster(RasterChunk {
            bands: RasterBands::from_rasters(vec![hours])?,
            ..burnt.grid
        }))
    }
}

pub fn is_at_the_edge(GridCell { row, column }: GridCell, rows: usize, columns: usize) -> bool {
    // cells at the border have no slope, so a fire ends one cell before it
    row.min(column) <= 1 || row + 2 >= rows || column + 2 >= columns
}

pub struct FirePath {
    search: FireSearch,
    destination: Coord,
    finest_resolution: f64,
}

impl FirePath {
    pub fn new(search: FireSearch, destination: Coord) -> FirePath {
        FirePath {
            search,
            destination,
            finest_resolution: 0.0,
        }
    }
}

impl Transform for FirePath {
    fn identity(&self) -> String {
        format!(
            "FirePath {:?} destination={:?}",
            self.search, self.destination
        )
    }

    fn constraint(&self) -> Constraint {
        raster_to_features(self.search.input())
    }

    fn configure(&mut self, _input: &Caps, area: InputArea, _output: &Caps) -> Result<()> {
        self.finest_resolution = area.grid.base_resolution;
        self.search.check("fire path")?;
        let FireSearch { region, crs, .. } = &self.search;
        check_inside(region, crs, &self.destination, "destination")
    }

    fn region(&self) -> Option<Bbox> {
        Some(self.search.region)
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(*out)
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let BurntRegion { grid, arrival } =
            self.search
                .run(out, input, self.finest_resolution, f64::INFINITY)?;
        let destination = cell_under(&grid, &self.destination);
        let at_destination = |reason: &str| {
            let Coord { x, y } = self.destination;
            let resolution = grid.resolution;
            Error::FireInput(format!(
                "the destination at {x}, {y} {reason}, at {resolution} per pixel"
            ))
        };
        let not_reached = || at_destination("is not reached: no ground that burns leads to it");
        let arrival = arrival.ok_or_else(not_reached)?;
        let path = arrival.path_to(destination).ok_or_else(not_reached)?;
        if path.len() == 1 {
            return Err(at_destination("burns from the start"));
        }
        let costs = arrival.costs();
        let minutes = costs.data()[destination.row * costs.width() + destination.column];
        let reaches_edge = costs.data().iter().enumerate().any(|(index, reached)| {
            let (rows, columns) = (costs.height(), costs.width());
            let cell = GridCell {
                row: index / columns,
                column: index % columns,
            };
            *reached < minutes && is_at_the_edge(cell, rows, columns)
        });
        let feature = VectorFeature {
            id: 1,
            geometry: line_through_centers(&grid, &path),
            properties: HashMap::from([
                ("hours".to_string(), Value::from(minutes / MINUTES_PER_HOUR)),
                ("reaches_edge".to_string(), Value::from(reaches_edge)),
            ]),
        };
        Ok(Chunk::Vector(VectorChunk::new(
            vec![feature],
            out.bbox,
            out.resolution,
            grid.crs.clone(),
        )))
    }
}
