use std::f64::consts::PI;

use super::geometry::{Vertex, length, minus, plan_distance, plus, scaled};

// gdal's default OGR_ARC_STEPSIZE, in degrees
const ARC_STEP: f64 = 4.0;

#[derive(Debug, Clone, Copy)]
pub(super) struct Ellipse {
    pub center: Vertex,
    pub primary_radius: f64,
    pub secondary_radius: f64,
    pub clockwise_rotation: f64,
}

impl Ellipse {
    pub(super) fn circle(center: Vertex, radius: f64) -> Ellipse {
        Ellipse {
            center,
            primary_radius: radius,
            secondary_radius: radius,
            clockwise_rotation: 0.0,
        }
    }

    pub(super) fn arc(&self, clockwise_start: f64, clockwise_end: f64) -> Vec<Vertex> {
        // gdal's approximateArcAngles, whose degrees run clockwise
        let full_circle = (clockwise_end - clockwise_start).abs() == 360.0;
        let start = -clockwise_start;
        let end = -clockwise_end;
        let count = (((end - start).abs() / ARC_STEP).ceil() as usize + 1).max(2);
        let slice = (end - start) / (count - 1) as f64;
        let rotation = self.clockwise_rotation * PI / 180.0;
        let mut line: Vec<Vertex> = (0..count)
            .map(|index| {
                let angle = (start + index as f64 * slice) * PI / 180.0;
                let x = angle.cos() * self.primary_radius;
                let y = angle.sin() * self.secondary_radius;
                [
                    self.center[0] + x * rotation.cos() + y * rotation.sin(),
                    self.center[1] - x * rotation.sin() + y * rotation.cos(),
                    self.center[2],
                ]
            })
            .collect();
        if full_circle {
            line[count - 1] = line[0];
        }
        line
    }
}

pub(super) fn end_after_start(start: f64, end: f64) -> f64 {
    let end = if start > end { end + 360.0 } else { end };
    // gdal draws the arc the wrong way or drops it when the angles are more than a turn apart
    if (0.0..=361.0).contains(&(end - start)) {
        return end;
    }
    start + (end - start).rem_euclid(360.0)
}

#[derive(Debug, Clone, Copy)]
pub(super) struct BulgeVertex {
    pub at: Vertex,
    pub bulge: f64,
}

pub(super) fn close_bulges(vertices: &mut Vec<BulgeVertex>) {
    let (Some(&first), Some(last)) = (vertices.first(), vertices.last()) else {
        return;
    };
    if plan_distance(first.at, last.at) > 0.0 {
        vertices.push(first);
    }
}

pub(super) fn bulge_line(vertices: &[BulgeVertex]) -> Vec<Vertex> {
    let mut line: Vec<Vertex> = vertices.iter().take(1).map(|vertex| vertex.at).collect();
    for pair in vertices.windows(2) {
        let [start, end] = pair else { unreachable!() };
        // gdal draws no arc between vertices of different elevations
        if start.bulge != 0.0 && start.at[2] == end.at[2] {
            line.extend(bulge_arc(start.at, end.at, start.bulge).into_iter().skip(1));
        } else {
            line.push(end.at);
        }
    }
    line
}

fn bulge_arc(start: Vertex, end: Vertex, bulge: f64) -> Vec<Vertex> {
    let chord = plan_distance(start, end);
    // dxf bulges are the tangent of a quarter of the arc's counterclockwise sweep
    let sweep = 4.0 * bulge.atan() * 180.0 / PI;
    if chord == 0.0 || sweep.abs() < ARC_STEP / 2.0 {
        return vec![start, end];
    }
    let height = bulge * chord / 2.0;
    let radius = (height / 2.0 + chord * chord / (8.0 * height)).abs();
    let apothem = (radius - height.abs()) * bulge.signum();
    let back = minus(start, end);
    let center = [
        end[0] + 0.5 * back[0] + back[1] / chord * apothem,
        end[1] + 0.5 * back[1] - back[0] / chord * apothem,
        start[2],
    ];
    // gdal turns clockwise arcs that rise by half a circle, which decides how many steps a rounded sweep takes
    let half_turn = if bulge < 0.0 && end[1] > start[1] {
        180.0
    } else {
        0.0
    };
    let clockwise_angle = |vertex: Vertex| {
        let angle = (center[1] - vertex[1]).atan2(center[0] - vertex[0]) * 180.0 / PI + half_turn;
        if angle > 0.0 {
            -(angle - 180.0)
        } else {
            -(angle + 180.0)
        }
    };
    let clockwise_start = clockwise_angle(start);
    let clockwise_end = clockwise_angle(end);
    let missing_turns = ((clockwise_start - sweep - clockwise_end) / 360.0).round();
    let circle = Ellipse {
        clockwise_rotation: half_turn,
        ..Ellipse::circle(center, radius)
    };
    let mut line = circle.arc(clockwise_start, clockwise_end + 360.0 * missing_turns);
    line[0] = start;
    let last = line.len() - 1;
    line[last] = end;
    line
}

pub(super) struct Spline {
    pub degree: usize,
    pub control_points: Vec<Vertex>,
    pub knots: Vec<f64>,
    pub weights: Vec<f64>,
}

// gdal draws a spline with this many vertices for every control point
const VERTICES_PER_CONTROL_POINT: usize = 8;

impl Spline {
    pub(super) fn line(mut self) -> Result<Vec<Vertex>, String> {
        let count = self.control_points.len();
        let order = self.degree + 1;
        if self.degree == 0 || count < order {
            return Err(format!(
                "a spline of degree {} needs at least {order} control points and has {count}",
                self.degree
            ));
        }
        if self.knots.is_empty() {
            self.knots = open_uniform_knots(count, order);
        }
        if self.knots.len() != count + order {
            return Err(format!(
                "a spline of degree {} with {count} control points needs {} knots and has {}",
                self.degree,
                count + order,
                self.knots.len()
            ));
        }
        if self.knots.windows(2).any(|pair| pair[1] < pair[0]) {
            return Err("the knots of a spline decrease".to_string());
        }
        if self.weights.is_empty() {
            self.weights = vec![1.0; count];
        }
        if self.weights.len() != count {
            return Err(format!(
                "a spline with {count} control points has {} weights",
                self.weights.len()
            ));
        }
        // the curve of a closed spline covers only these knots, and gdal runs on past them to the end control points
        let first = self.knots[self.degree];
        let last = self.knots[count];
        if first == last {
            return Err("the knots of a spline are all equal".to_string());
        }
        let vertex_count = count * VERTICES_PER_CONTROL_POINT;
        let step = (last - first) / (vertex_count - 1) as f64;
        // gdal's rbspline2 takes a parameter this close to the last knot as the last knot
        let end_margin = 5e-6 * (last - first);
        let mut parameter = first;
        let mut line = Vec::with_capacity(vertex_count);
        for _ in 0..vertex_count {
            if last - parameter < end_margin {
                parameter = last;
            }
            line.push(self.vertex_at(parameter));
            parameter += step;
        }
        Ok(line)
    }

    fn vertex_at(&self, parameter: f64) -> Vertex {
        let span = self.span_of(parameter);
        let first = span - self.degree;
        let basis = self.basis_at(span, parameter);
        let weighted: Vec<f64> = basis
            .iter()
            .zip(&self.weights[first..])
            .map(|(basis, weight)| basis * weight)
            .collect();
        let total: f64 = weighted.iter().sum();
        weighted
            .iter()
            .zip(&self.control_points[first..])
            .fold([0.0; 3], |sum, (weight, point)| {
                plus(sum, scaled(*point, weight / total))
            })
    }

    fn span_of(&self, parameter: f64) -> usize {
        let domain = &self.knots[self.degree..=self.control_points.len()];
        let last = domain[domain.len() - 1];
        // the last knot belongs to the span before it
        let after = if parameter < last {
            domain.partition_point(|&knot| knot <= parameter)
        } else {
            domain.partition_point(|&knot| knot < last)
        };
        self.degree + after - 1
    }

    fn basis_at(&self, span: usize, parameter: f64) -> Vec<f64> {
        // the cox-de boor recurrence over the degree + 1 functions that are not zero in the span
        let mut basis = vec![0.0; self.degree + 2];
        basis[self.degree] = 1.0;
        let first = span - self.degree;
        let ratio = |part: f64, whole: f64| if whole == 0.0 { 0.0 } else { part / whole };
        for degree in 1..=self.degree {
            for index in self.degree - degree..=self.degree {
                let knot = |offset: usize| self.knots[first + index + offset];
                let rising = ratio((parameter - knot(0)) * basis[index], knot(degree) - knot(0));
                let falling = ratio(
                    (knot(degree + 1) - parameter) * basis[index + 1],
                    knot(degree + 1) - knot(1),
                );
                basis[index] = rising + falling;
            }
        }
        basis.truncate(self.degree + 1);
        basis
    }
}

fn open_uniform_knots(count: usize, order: usize) -> Vec<f64> {
    (0..count + order)
        .map(|index| (index + 1).clamp(order, count + 1) - order)
        .map(|knot| knot as f64)
        .collect()
}

pub(super) fn line_through(points: &[Vertex], end_direction: Option<Vertex>) -> Vec<Vertex> {
    // gdal's InterpolateSpline: a cubic through the points with chord length parameters and both end tangents
    let mut data: Vec<Vertex> = points.to_vec();
    data.dedup();
    let chords: Vec<f64> = data
        .windows(2)
        .map(|pair| length(minus(pair[1], pair[0])))
        .collect();
    let mut parameters = vec![0.0];
    for chord in &chords {
        parameters.push(parameters[parameters.len() - 1] + chord);
    }
    // points this unevenly spaced leave two knots equal, and gdal keeps the straight line
    if data.len() < 2 || parameters.windows(2).any(|pair| pair[0] == pair[1]) {
        return points.to_vec();
    }
    let last = data.len() - 1;
    let total = parameters[last];
    let start_tangent = scaled(minus(data[1], data[0]), total / chords[0]);
    let end_tangent = match end_direction {
        Some(direction) => scaled(direction, total),
        None => scaled(minus(data[last], data[last - 1]), total / chords[last - 1]),
    };
    parameters.iter_mut().for_each(|value| *value /= total);

    let degree = 3;
    let mut knots = vec![0.0; degree];
    knots.extend(&parameters);
    knots.extend([1.0; 3]);
    let mut spline = Spline {
        degree,
        control_points: vec![[0.0; 3]; data.len() + 2],
        weights: vec![1.0; data.len() + 2],
        knots,
    };
    let mut rows = vec![
        BandRow {
            before: 0.0,
            diagonal: 1.0,
            after: 0.0,
            value: data[0],
        },
        BandRow {
            before: -1.0,
            diagonal: 1.0,
            after: 0.0,
            value: scaled(start_tangent, parameters[1] / 3.0),
        },
    ];
    for index in 1..last {
        let basis = spline.basis_at(degree + index, parameters[index]);
        rows.push(BandRow {
            before: basis[0],
            diagonal: basis[1],
            after: basis[2],
            value: data[index],
        });
    }
    rows.push(BandRow {
        before: 0.0,
        diagonal: -1.0,
        after: 1.0,
        value: scaled(end_tangent, (1.0 - parameters[last - 1]) / 3.0),
    });
    rows.push(BandRow {
        before: 0.0,
        diagonal: 1.0,
        after: 0.0,
        value: data[last],
    });
    spline.control_points = solve_band(rows);
    spline
        .line()
        .expect("the knots and weights are built for these control points")
}

struct BandRow {
    before: f64,
    diagonal: f64,
    after: f64,
    value: Vertex,
}

fn solve_band(mut rows: Vec<BandRow>) -> Vec<Vertex> {
    for index in 1..rows.len() {
        let (solved, rest) = rows.split_at_mut(index);
        let above = &solved[index - 1];
        let row = &mut rest[0];
        let factor = row.before / above.diagonal;
        row.diagonal -= factor * above.after;
        row.value = minus(row.value, scaled(above.value, factor));
    }
    let mut solution = vec![[0.0; 3]; rows.len()];
    let mut below = [0.0; 3];
    for (index, row) in rows.iter().enumerate().rev() {
        let known = scaled(below, row.after);
        below = minus(row.value, known).map(|part| part / row.diagonal);
        solution[index] = below;
    }
    solution
}
