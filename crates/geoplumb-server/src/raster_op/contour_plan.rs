use geoplumb::{Bbox, Crs};
use terrano_core::{RegionPolygon, rasterize};
use topoi_core::{Coord, convex_hull};

use super::shapes::{ValuedShapes, lines_of};

pub(super) fn cells_inside_hull(
    corners: &[Coord],
    area: &Bbox,
    columns: usize,
    rows: usize,
) -> Vec<bool> {
    let hull = convex_hull(corners);
    let ring = hull.exterior().coords().iter();
    let hull = RegionPolygon {
        value: 1.0,
        rings: vec![ring.map(|at| (at.x, at.y)).collect()],
    };
    let bounds = (area.min_x, area.min_y, area.max_x, area.max_y);
    let inside = rasterize(&[hull], columns, rows, bounds, 1.0, 0.0);
    inside.data().iter().map(|value| *value == 1.0).collect()
}

#[derive(Debug, Clone, Copy)]
pub(super) struct ContourPlan {
    // around the area in units of the crs, so that the ground up to its edge has a line on the other side
    pub(super) margin: f64,
    // of a place in the area or the margin to the nearest line, along rows and columns
    pub(super) longest_way_to_a_line: f64,
}

// cells of the longer side of the area
const SIDE: usize = 256;
// a plan can go on for many kilometres, and the margin is solved with the area
const WIDEST_MARGIN: usize = SIDE / 2;

struct CoarseGrid {
    area: Bbox,
    cell: f64,
    columns: usize,
    rows: usize,
}

impl CoarseGrid {
    fn new(area: &Bbox) -> CoarseGrid {
        let cell = area.width().max(area.height()) / SIDE as f64;
        let cells = |length: f64| (length / cell).ceil().max(1.0) as usize + 2 * WIDEST_MARGIN;
        CoarseGrid {
            area: *area,
            cell,
            columns: cells(area.width()),
            rows: cells(area.height()),
        }
    }

    fn cell_at(&self, place: &Coord) -> Option<usize> {
        let margin = WIDEST_MARGIN as f64;
        let column = ((place.x - self.area.min_x) / self.cell + margin).floor();
        let row = ((self.area.max_y - place.y) / self.cell + margin).floor();
        let is_on_grid =
            (0.0..self.columns as f64).contains(&column) && (0.0..self.rows as f64).contains(&row);
        is_on_grid.then_some(row as usize * self.columns + column as usize)
    }

    fn middle_of(&self, cell: usize) -> Coord {
        let from_edge = |index: usize| index as f64 + 0.5 - WIDEST_MARGIN as f64;
        Coord::new(
            self.area.min_x + from_edge(cell % self.columns) * self.cell,
            self.area.max_y - from_edge(cell / self.columns) * self.cell,
        )
    }

    fn cells_outside_area(&self, cell: usize) -> usize {
        let beyond = |index: usize, count: usize| {
            let last = count - WIDEST_MARGIN - 1;
            WIDEST_MARGIN
                .saturating_sub(index)
                .max(index.saturating_sub(last))
        };
        beyond(cell % self.columns, self.columns).max(beyond(cell / self.columns, self.rows))
    }

    fn mark(&self, line: &[Coord], is_marked: &mut [bool]) {
        let widest = self.area.expand(WIDEST_MARGIN as f64 * self.cell);
        for ends in line.windows(2) {
            let (from, to) = (ends[0], ends[1]);
            let is_beside = from.x.max(to.x) < widest.min_x
                || from.x.min(to.x) > widest.max_x
                || from.y.max(to.y) < widest.min_y
                || from.y.min(to.y) > widest.max_y;
            if is_beside {
                continue;
            }
            let steps = (2.0 * (to.x - from.x).hypot(to.y - from.y) / self.cell).ceil();
            for step in 0..=steps as usize {
                let along = step as f64 / steps.max(1.0);
                let place = Coord::new(
                    from.x + along * (to.x - from.x),
                    from.y + along * (to.y - from.y),
                );
                if let Some(cell) = self.cell_at(&place) {
                    is_marked[cell] = true;
                }
            }
        }
    }

    fn cells_enclosed_with_margin(&self, margin: usize, places: &[usize]) -> usize {
        let within = places
            .iter()
            .filter(|cell| self.cells_outside_area(**cell) <= margin);
        let corners: Vec<Coord> = within.map(|cell| self.middle_of(*cell)).collect();
        let (columns, rows) = (
            self.columns - 2 * WIDEST_MARGIN,
            self.rows - 2 * WIDEST_MARGIN,
        );
        let inside = cells_inside_hull(&corners, &self.area, columns, rows);
        inside.into_iter().filter(|is_inside| *is_inside).count()
    }

    fn steps_to_marked(&self, is_marked: &[bool]) -> Vec<usize> {
        let farther_than_any = self.columns + self.rows;
        let start = |is_marked: &bool| if *is_marked { 0 } else { farther_than_any };
        let mut steps: Vec<usize> = is_marked.iter().map(start).collect();
        for cell in 0..steps.len() {
            if cell % self.columns > 0 {
                steps[cell] = steps[cell].min(steps[cell - 1] + 1);
            }
            if cell >= self.columns {
                steps[cell] = steps[cell].min(steps[cell - self.columns] + 1);
            }
        }
        for cell in (0..steps.len()).rev() {
            if (cell + 1) % self.columns > 0 {
                steps[cell] = steps[cell].min(steps[cell + 1] + 1);
            }
            if cell + self.columns < steps.len() {
                steps[cell] = steps[cell].min(steps[cell + self.columns] + 1);
            }
        }
        steps
    }
}

impl ContourPlan {
    pub(super) fn new(
        contours: &ValuedShapes,
        spot_heights: Option<&ValuedShapes>,
        crs: &Crs,
        area: &Bbox,
    ) -> Result<ContourPlan, String> {
        let grid = CoarseGrid::new(area);
        let mut is_marked = vec![false; grid.columns * grid.rows];
        for contour in contours.0.geometries_in(crs)? {
            for line in lines_of(&contour) {
                grid.mark(line, &mut is_marked);
            }
        }
        let marked = is_marked.iter().enumerate().filter(|(_, marked)| **marked);
        let mut places: Vec<usize> = marked.map(|(cell, _)| cell).collect();
        if let Some(points) = spot_heights {
            let points = points.0.geometries_in(crs)?;
            let of_points = points.iter().flat_map(lines_of).flatten();
            places.extend(of_points.filter_map(|place| grid.cell_at(place)));
        }

        let enclosed = |margin: usize| grid.cells_enclosed_with_margin(margin, &places);
        // a few cells in a corner can need a line that is far away
        const SHARE_ENCLOSED: f64 = 0.998;
        let enough = SHARE_ENCLOSED * enclosed(WIDEST_MARGIN) as f64;
        let margins: Vec<usize> = (0..=WIDEST_MARGIN).collect();
        let narrowest = margins.partition_point(|margin| (enclosed(*margin) as f64) < enough);
        let steps = grid.steps_to_marked(&is_marked);
        let of_solved = steps
            .iter()
            .enumerate()
            .filter(|(cell, _)| grid.cells_outside_area(*cell) <= narrowest);
        let longest = of_solved.map(|(_, steps)| *steps).max().unwrap_or(0);
        Ok(ContourPlan {
            // a line is somewhere in its cell
            margin: (narrowest as f64 + 1.0) * grid.cell,
            longest_way_to_a_line: (longest as f64 + 1.0) * grid.cell,
        })
    }
}
