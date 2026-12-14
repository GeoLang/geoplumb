use std::f64::consts::PI;

use topoi_core::geojson::FeatureGeometry;
use topoi_core::{Coord, LineString, MultiPolygon, Polygon, Ring};

use crate::window::Bbox;

pub(super) fn ordered_bounds(first: Coord, second: Coord) -> Bbox {
    // gdal's TABFeature::SetMBR
    Bbox::new(
        first.x.min(second.x),
        first.y.min(second.y),
        first.x.max(second.x),
        first.y.max(second.y),
    )
}

struct Ellipse {
    center: Coord,
    x_radius: f64,
    y_radius: f64,
}

impl Ellipse {
    fn inscribed(first: Coord, second: Coord) -> Ellipse {
        Ellipse {
            center: Coord::new((first.x + second.x) / 2.0, (first.y + second.y) / 2.0),
            x_radius: ((second.x - first.x) / 2.0).abs(),
            y_radius: ((second.y - first.y) / 2.0).abs(),
        }
    }

    fn point_at(&self, angle: f64) -> Coord {
        Coord::new(
            self.center.x + self.x_radius * angle.cos(),
            self.center.y + self.y_radius * angle.sin(),
        )
    }

    fn push_arc(
        &self,
        points: &mut Vec<Coord>,
        point_count: i32,
        start_angle: f64,
        end_angle: f64,
    ) {
        // gdal's TABGenerateArc always runs counterclockwise
        let end_angle = match end_angle < start_angle {
            true => end_angle + 2.0 * PI,
            false => end_angle,
        };
        let step = (end_angle - start_angle) / (f64::from(point_count) - 1.0);
        let mut angle = 0.0;
        for index in 0..point_count {
            angle = start_angle + f64::from(index) * step;
            points.push(self.point_at(angle));
        }
        // gdal's TABGenerateArc adds the last point a second time
        points.push(self.point_at(angle));
    }
}

pub(super) fn close_ring(ring: &mut Vec<Coord>) {
    if ring.first().is_some_and(|first| ring.last() != Some(first)) {
        ring.push(ring[0]);
    }
}

pub(super) fn rectangle_polygon(
    bounds: &Bbox,
    corner_x_radius: f64,
    corner_y_radius: f64,
) -> Polygon {
    let Bbox {
        min_x,
        min_y,
        max_x,
        max_y,
    } = *bounds;
    if corner_x_radius == 0.0 || corner_y_radius == 0.0 {
        let ring = vec![
            Coord::new(min_x, min_y),
            Coord::new(max_x, min_y),
            Coord::new(max_x, max_y),
            Coord::new(min_x, max_y),
            Coord::new(min_x, min_y),
        ];
        return Polygon::new(Ring::new(ring), Vec::new());
    }
    // gdal caps the corner radii at half the rectangle, from the lower left corner counterclockwise
    let x_radius = corner_x_radius.min((max_x - min_x) / 2.0);
    let y_radius = corner_y_radius.min((max_y - min_y) / 2.0);
    let corners = [
        (min_x + x_radius, min_y + y_radius, PI, 3.0 * PI / 2.0),
        (max_x - x_radius, min_y + y_radius, 3.0 * PI / 2.0, 2.0 * PI),
        (max_x - x_radius, max_y - y_radius, 0.0, PI / 2.0),
        (min_x + x_radius, max_y - y_radius, PI / 2.0, PI),
    ];
    let mut ring = Vec::new();
    for (center_x, center_y, start_angle, end_angle) in corners {
        let corner = Ellipse {
            center: Coord::new(center_x, center_y),
            x_radius,
            y_radius,
        };
        corner.push_arc(&mut ring, 45, start_angle, end_angle);
    }
    close_ring(&mut ring);
    Polygon::new(Ring::new(ring), Vec::new())
}

pub(super) fn ellipse_polygon(first: Coord, second: Coord) -> Polygon {
    let mut ring = Vec::new();
    Ellipse::inscribed(first, second).push_arc(&mut ring, 180, 0.0, 2.0 * PI);
    close_ring(&mut ring);
    Polygon::new(Ring::new(ring), Vec::new())
}

pub(super) fn arc_line(
    first: Coord,
    second: Coord,
    start_degrees: f64,
    end_degrees: f64,
) -> Result<LineString, String> {
    if (end_degrees - start_degrees).abs() >= 721.0 {
        return Err(format!(
            "arc has the wrong start and end angles {start_degrees} and {end_degrees}"
        ));
    }
    // gdal's mitab spends a point on every 2 degrees of arc
    let sweep = match end_degrees < start_degrees {
        true => end_degrees + 360.0 - start_degrees,
        false => end_degrees - start_degrees,
    };
    let point_count = ((sweep / 2.0).abs() + 1.0) as i32;
    let mut points = Vec::new();
    Ellipse::inscribed(first, second).push_arc(
        &mut points,
        point_count.max(2),
        start_degrees * PI / 180.0,
        end_degrees * PI / 180.0,
    );
    Ok(LineString::new(points))
}

pub(super) fn text_point(bounds: &Bbox, height: f64, angle_degrees: f64) -> Coord {
    // gdal's mitab places a text at the lower left corner of its box before mapinfo rotates it about the upper left
    let sine = (angle_degrees * PI / 180.0).sin();
    let cosine = (angle_degrees * PI / 180.0).cos();
    if sine > 0.0 && cosine > 0.0 {
        Coord::new(bounds.min_x + height * sine, bounds.min_y)
    } else if sine > 0.0 && cosine < 0.0 {
        Coord::new(bounds.max_x, bounds.min_y - height * cosine)
    } else if sine < 0.0 && cosine < 0.0 {
        Coord::new(bounds.max_x + height * sine, bounds.max_y)
    } else {
        Coord::new(bounds.min_x, bounds.max_y - height * cosine)
    }
}

pub(super) fn polygons_geometry(mut polygons: Vec<Polygon>) -> Option<FeatureGeometry> {
    match polygons.len() {
        0 => None,
        1 => polygons.pop().map(FeatureGeometry::Polygon),
        _ => Some(FeatureGeometry::MultiPolygon(MultiPolygon::new(polygons))),
    }
}
