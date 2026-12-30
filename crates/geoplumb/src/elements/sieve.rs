use crate::bands::{RasterBands, narrowed_like};
use crate::caps::{Caps, Constraint, Dtype, ValueKind};
use crate::chunk::{Chunk, RasterChunk};
use crate::element::{InputArea, Transform};
use crate::elements::hydrology::check_region;
use crate::elements::raster_vector::one_band;
use crate::error::{Error, Result};
use crate::window::{Bbox, WindowReq};
use terrano_core::Raster;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Connectedness {
    Four,
    Eight,
}

struct Polygons {
    labels: Vec<Option<usize>>,
    values: Vec<f64>,
    sizes: Vec<u64>,
}

fn label_polygons(raster: &Raster, connectedness: Connectedness) -> Polygons {
    let (width, height) = (raster.width() as isize, raster.height() as isize);
    let data = raster.data();
    let sides: &[(isize, isize)] = &[(-1, 0), (1, 0), (0, -1), (0, 1)];
    let diagonals: &[(isize, isize)] = &[(-1, -1), (-1, 1), (1, -1), (1, 1)];
    let neighbours: Vec<(isize, isize)> = match connectedness {
        Connectedness::Four => sides.to_vec(),
        Connectedness::Eight => [sides, diagonals].concat(),
    };
    let mut polygons = Polygons {
        labels: vec![None; data.len()],
        values: Vec::new(),
        sizes: Vec::new(),
    };
    let mut stack = Vec::new();
    for start in 0..data.len() {
        if polygons.labels[start].is_some() || raster.is_nodata(data[start]) {
            continue;
        }
        let label = polygons.values.len();
        let value = data[start];
        polygons.values.push(value);
        polygons.sizes.push(0);
        polygons.labels[start] = Some(label);
        stack.push(start);
        while let Some(index) = stack.pop() {
            polygons.sizes[label] += 1;
            let (row, column) = ((index as isize) / width, (index as isize) % width);
            for (row_step, column_step) in &neighbours {
                let (neighbour_row, neighbour_column) = (row + row_step, column + column_step);
                let inside =
                    (0..height).contains(&neighbour_row) && (0..width).contains(&neighbour_column);
                if !inside {
                    continue;
                }
                let neighbour = (neighbour_row * width + neighbour_column) as usize;
                if polygons.labels[neighbour].is_none() && data[neighbour] == value {
                    polygons.labels[neighbour] = Some(label);
                    stack.push(neighbour);
                }
            }
        }
    }
    polygons
}

fn largest_neighbours(
    polygons: &Polygons,
    width: usize,
    connectedness: Connectedness,
) -> Vec<Option<usize>> {
    let labels = &polygons.labels;
    let mut largest = vec![None; polygons.sizes.len()];
    let mut compare = |first: Option<usize>, second: Option<usize>| {
        let (Some(first), Some(second)) = (first, second) else {
            return;
        };
        if first == second {
            return;
        }
        // GDALSieveFilter's CompareNeighbour replaces a largest neighbour only by a strictly larger one
        let sizes = &polygons.sizes;
        if largest[first].is_none_or(|current: usize| sizes[current] < sizes[second]) {
            largest[first] = Some(second);
        }
        if largest[second].is_none_or(|current: usize| sizes[current] < sizes[first]) {
            largest[second] = Some(first);
        }
    };
    let diagonal = connectedness == Connectedness::Eight;
    for (index, &this) in labels.iter().enumerate() {
        let (row, column) = (index / width, index % width);
        if row > 0 {
            compare(this, labels[index - width]);
            if diagonal && column > 0 {
                compare(this, labels[index - width - 1]);
            }
            if diagonal && column + 1 < width {
                compare(this, labels[index - width + 1]);
            }
        }
        if column > 0 {
            compare(this, labels[index - 1]);
        }
    }
    largest
}

#[derive(Debug, Clone, Copy)]
enum Merge {
    Unresolved,
    Into(usize),
    Unchanged,
}

fn gdal_sieve(raster: &Raster, threshold: u32, connectedness: Connectedness) -> Vec<f64> {
    let polygons = label_polygons(raster, connectedness);
    let largest = largest_neighbours(&polygons, raster.width(), connectedness);
    let large = |polygon: usize| polygons.sizes[polygon] >= u64::from(threshold);
    let mut merges: Vec<Merge> = (0..polygons.sizes.len())
        .map(|polygon| {
            if large(polygon) {
                Merge::Unchanged
            } else {
                Merge::Unresolved
            }
        })
        .collect();
    let mut walked_from = vec![usize::MAX; merges.len()];
    for start in 0..merges.len() {
        if !matches!(merges[start], Merge::Unresolved) {
            continue;
        }
        // GDALSieveFilter follows largest neighbours from a small polygon to the first one at the threshold, and a walk that ends or loops before it leaves the polygon unchanged
        walked_from[start] = start;
        let mut walk = vec![start];
        let mut current = start;
        let merge = loop {
            let Some(next) = largest[current] else {
                break Merge::Unchanged;
            };
            if large(next) {
                break Merge::Into(next);
            }
            if !matches!(merges[next], Merge::Unresolved) {
                break merges[next];
            }
            if walked_from[next] == start {
                break Merge::Unchanged;
            }
            walked_from[next] = start;
            walk.push(next);
            current = next;
        };
        for polygon in walk {
            merges[polygon] = merge;
        }
    }
    raster
        .data()
        .iter()
        .zip(&polygons.labels)
        .map(|(&value, label)| match label.map(|label| merges[label]) {
            Some(Merge::Into(target)) => polygons.values[target],
            _ if raster.is_nodata(value) => f64::NAN,
            _ => value,
        })
        .collect()
}

pub(crate) fn check_integer_band(element: &str, input: &Caps) -> Result<()> {
    let dtype = input.raster().dtypes.band(0);
    if matches!(dtype, Dtype::F32 | Dtype::F64) {
        return Err(Error::InvalidGraph(format!(
            "{element} compares cells as integers as GDAL does, so it needs an integer band, got {dtype:?}"
        )));
    }
    Ok(())
}

pub(crate) fn region_within_input_extent(
    element: &str,
    region: Option<Bbox>,
    area: InputArea,
) -> Result<Bbox> {
    if let Some(region) = &region {
        check_region(element, region)?;
    }
    match (region, area.data_bounds, area.extent) {
        (Some(region), Some(bounds), _) => region.intersection(&bounds).ok_or_else(|| {
            Error::InvalidGraph(format!(
                "{element} region {region:?} does not overlap its input's extent {bounds:?}"
            ))
        }),
        (Some(region), None, _) => Ok(region),
        (None, _, Some(extent)) => Ok(extent),
        (None, _, None) => Err(Error::InvalidGraph(format!(
            "{element} without a region runs over its whole input, which has no extent"
        ))),
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum SmallestPatch {
    Cells(u32),
    // in square units of the crs, so a coarse level loses no patch the finest one has
    Area(f64),
}

impl SmallestPatch {
    fn cells(self, resolution: f64) -> u32 {
        // 1000 m2 of cells of 10 m can come out a hair above 10 cells
        const PART_OF_A_CELL: f64 = 1e-6;
        match self {
            SmallestPatch::Cells(cells) => cells,
            SmallestPatch::Area(area) => {
                (area / (resolution * resolution) - PART_OF_A_CELL).ceil() as u32
            }
        }
    }
}

pub struct Sieve {
    smallest: SmallestPatch,
    pub connectedness: Connectedness,
    region: Option<Bbox>,
}

impl Sieve {
    pub fn new(threshold: u32, connectedness: Connectedness, region: Option<Bbox>) -> Sieve {
        Sieve {
            smallest: SmallestPatch::Cells(threshold),
            connectedness,
            region,
        }
    }

    pub fn with_smallest_area(
        square_units: f64,
        connectedness: Connectedness,
        region: Option<Bbox>,
    ) -> Sieve {
        Sieve {
            smallest: SmallestPatch::Area(square_units),
            connectedness,
            region,
        }
    }
}

impl Transform for Sieve {
    fn identity(&self) -> String {
        let smallest = match self.smallest {
            SmallestPatch::Cells(cells) => format!("threshold={cells}"),
            SmallestPatch::Area(area) => format!("smallest_area={area:?}"),
        };
        format!(
            "Sieve {smallest} connectedness={:?} region={:?}",
            self.connectedness, self.region
        )
    }

    fn constraint(&self) -> Constraint {
        Constraint::Identity(one_band(ValueKind::Categorical))
    }

    fn configure(&mut self, input: &Caps, area: InputArea, _output: &Caps) -> Result<()> {
        check_integer_band("sieve", input)?;
        self.region = Some(region_within_input_extent("sieve", self.region, area)?);
        Ok(())
    }

    fn region(&self) -> Option<Bbox> {
        self.region
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(*out)
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let input = input.raster()?.crop_to(&out.bbox);
        let band = input
            .bands
            .band(0)
            .ok_or(Error::Source("empty input chunk".into()))?;
        let sieved = gdal_sieve(
            &*band.to_raster()?,
            self.smallest.cells(input.resolution),
            self.connectedness,
        );
        let sieved = narrowed_like(
            band,
            input.width(),
            input.height(),
            input.resolution,
            sieved,
        )?;
        Ok(Chunk::Raster(RasterChunk {
            bands: RasterBands::new(vec![sieved])?,
            bbox: input.bbox,
            resolution: input.resolution,
            crs: input.crs.clone(),
        }))
    }
}
