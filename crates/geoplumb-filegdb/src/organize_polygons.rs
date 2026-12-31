use std::collections::HashSet;

use topoi_core::{Coord, Envelope, Polygon, Ring};

pub trait RingVertex: Copy {
    fn xy(&self) -> Coord;
}

impl RingVertex for Coord {
    fn xy(&self) -> Coord {
        *self
    }
}

impl RingVertex for [f64; 3] {
    fn xy(&self) -> Coord {
        Coord::new(self[0], self[1])
    }
}

pub fn organize_polygons<V: RingVertex>(rings: Vec<Vec<V>>) -> Vec<Vec<Vec<V>>> {
    // gdal's organizePolygons returns a single ring as its polygon without looking at it
    if rings.len() <= 1 {
        return rings.into_iter().map(|ring| vec![ring]).collect();
    }
    let rings = with_self_touching_rings_split(rings);
    let nesting_rings: Vec<NestingRing> = rings
        .iter()
        .map(|ring| {
            let coords: Vec<Coord> = ring.iter().map(RingVertex::xy).collect();
            NestingRing {
                envelope: Envelope::from_coords(&coords),
                area: linear_area(&coords),
                point_count: coords.len(),
                coords,
            }
        })
        .collect();
    let nesting = polygon_nesting(&nesting_rings);
    let mut rings: Vec<Option<Vec<V>>> = rings.into_iter().map(Some).collect();
    let mut take = |ring: usize| rings[ring].take().expect("each ring is placed once");
    nesting
        .into_iter()
        .map(|(exterior, holes)| {
            std::iter::once(take(exterior))
                .chain(holes.into_iter().map(&mut take))
                .collect()
        })
        .collect()
}

pub fn polygons_from_rings(rings: Vec<Vec<Coord>>) -> Vec<Polygon> {
    organize_polygons(rings)
        .into_iter()
        .map(|rings| {
            let mut rings = rings.into_iter().map(Ring::new);
            let exterior = rings
                .next()
                .expect("organize_polygons gives each polygon a ring");
            Polygon::new(exterior, rings.collect())
        })
        .collect()
}

fn with_self_touching_rings_split<V: RingVertex>(rings: Vec<Vec<V>>) -> Vec<Vec<V>> {
    // gdal's organizePolygons appends the rings MakeValid splits a self-touching ring into after every other ring
    let mut kept = Vec::with_capacity(rings.len());
    let mut split = Vec::new();
    for ring in rings {
        match self_touching_ring_loops(&ring) {
            Some(loops) => split.extend(loops),
            None => kept.push(ring),
        }
    }
    kept.extend(split);
    kept
}

fn self_touching_ring_loops<V: RingVertex>(ring: &[V]) -> Option<Vec<Vec<V>>> {
    // gdal 3.13's organizePolygons splits a ring that repeats a vertex when geos finds it valid as a self-touching ring forming holes
    let open = ring.split_last()?.1;
    let mut seen = HashSet::new();
    if open
        .iter()
        .all(|vertex| seen.insert(coord_bits(vertex.xy())))
    {
        return None;
    }
    let mut vertices: Vec<V> = Vec::with_capacity(ring.len());
    for &vertex in ring {
        // geos skips repeated consecutive points
        if vertices.last().is_none_or(|last| last.xy() != vertex.xy()) {
            vertices.push(vertex);
        }
    }
    let loops = simple_loops(&vertices);
    if loops.len() < 2 || loops.iter().any(|ring_loop| ring_loop.len() < 4) {
        return None;
    }
    let coords: Vec<Vec<Coord>> = loops
        .iter()
        .map(|ring_loop| ring_loop.iter().map(RingVertex::xy).collect())
        .collect();
    if segments_cross(&coords) {
        return None;
    }
    let shell = (0..coords.len())
        .max_by(|&a, &b| linear_area(&coords[a]).total_cmp(&linear_area(&coords[b])))
        .expect("there are at least two loops");
    let holes: Vec<usize> = (0..coords.len())
        .filter(|&loop_index| loop_index != shell)
        .collect();
    // geos takes a loop as a hole only when it winds against the shell
    let shell_winding = signed_linear_area(&coords[shell]).signum();
    let holes_inside_shell = holes.iter().all(|&hole| {
        signed_linear_area(&coords[hole]).signum() == -shell_winding
            && ring_inside(&coords[hole], &coords[shell])
    });
    let holes_apart = holes.iter().all(|&hole| {
        holes
            .iter()
            .all(|&other| other == hole || !ring_inside(&coords[hole], &coords[other]))
    });
    if !holes_inside_shell || !holes_apart {
        return None;
    }
    let mut loops: Vec<Option<Vec<V>>> = loops.into_iter().map(Some).collect();
    let mut take = |loop_index: usize| loops[loop_index].take().expect("each loop is placed once");
    Some(
        std::iter::once(take(shell))
            .chain(holes.into_iter().map(&mut take))
            .collect(),
    )
}

fn coord_bits(coord: Coord) -> (u64, u64) {
    // adding zero turns -0 into 0, which c++ compares equal
    ((coord.x + 0.0).to_bits(), (coord.y + 0.0).to_bits())
}

fn simple_loops<V: RingVertex>(vertices: &[V]) -> Vec<Vec<V>> {
    let mut path: Vec<V> = Vec::with_capacity(vertices.len());
    let mut loops = Vec::new();
    for &vertex in vertices {
        match path.iter().position(|step| step.xy() == vertex.xy()) {
            Some(start) => {
                let mut closed = path.split_off(start);
                closed.push(vertex);
                loops.push(closed);
                path.push(vertex);
            }
            None => path.push(vertex),
        }
    }
    loops
}

fn segments_cross(loops: &[Vec<Coord>]) -> bool {
    let segments: Vec<(Coord, Coord)> = loops
        .iter()
        .flat_map(|ring_loop| ring_loop.windows(2).map(|pair| (pair[0], pair[1])))
        .collect();
    segments.iter().enumerate().any(|(index, &first)| {
        segments[index + 1..]
            .iter()
            .any(|&second| segments_meet_off_their_ends(first, second))
    })
}

fn segments_meet_off_their_ends(first: (Coord, Coord), second: (Coord, Coord)) -> bool {
    let (a, b) = first;
    let (c, d) = second;
    let shared_end = [a, b].iter().any(|end| *end == c || *end == d);
    let side = |p: Coord, q: Coord, r: Coord| {
        ((q.x - p.x) * (r.y - p.y) - (q.y - p.y) * (r.x - p.x)).signum()
    };
    let (abc, abd, cda, cdb) = (side(a, b, c), side(a, b, d), side(c, d, a), side(c, d, b));
    if abc == 0.0 && abd == 0.0 {
        let within = |p: Coord, q: Coord, r: Coord| {
            r != p
                && r != q
                && r.x >= p.x.min(q.x)
                && r.x <= p.x.max(q.x)
                && r.y >= p.y.min(q.y)
                && r.y <= p.y.max(q.y)
        };
        return within(a, b, c) || within(a, b, d) || within(c, d, a) || within(c, d, b);
    }
    if shared_end {
        return false;
    }
    let touches = |s1: f64, s2: f64| s1 == 0.0 || s2 == 0.0 || s1 != s2;
    touches(abc, abd) && touches(cda, cdb)
}

pub struct NestingRing {
    pub coords: Vec<Coord>,
    pub envelope: Option<Envelope>,
    pub area: f64,
    pub point_count: usize,
}

pub fn polygon_nesting(rings: &[NestingRing]) -> Vec<(usize, Vec<usize>)> {
    // gdal's organizePolygons makes every ring a polygon of its own when one has fewer than four points
    if rings.iter().any(|ring| ring.point_count < 4) {
        return (0..rings.len()).map(|ring| (ring, Vec::new())).collect();
    }
    let envelope = |ring: usize| {
        rings[ring]
            .envelope
            .expect("rings of four points or more have an envelope")
    };
    // gdal's organizePolygons nests rings by containment, since some files wind exterior rings counterclockwise
    let mut by_area: Vec<usize> = (0..rings.len()).collect();
    by_area.sort_by(|&a, &b| rings[b].area.total_cmp(&rings[a].area));
    // gdal's organizePolygons tries the rings at least as large from the smallest up, equal areas in the first order
    let mut ascending = by_area.clone();
    ascending.sort_by(|&a, &b| rings[a].area.total_cmp(&rings[b].area));
    let mut enclosing: Vec<Option<usize>> = vec![None; rings.len()];
    let mut top_level = vec![true; rings.len()];
    for &ring in by_area.iter().skip(1) {
        let start = ascending.partition_point(|&other| rings[other].area < rings[ring].area);
        let container = ascending[start..].iter().copied().find(|&larger| {
            larger != ring
                && envelope_contains(&envelope(larger), &envelope(ring))
                && ring_inside(&rings[ring].coords, &rings[larger].coords)
        });
        // gdal's organizePolygons makes a ring inside a hole an island of its own
        if let Some(larger) = container.filter(|&larger| top_level[larger]) {
            top_level[ring] = false;
            enclosing[ring] = Some(larger);
        }
    }
    let mut holes: Vec<Vec<usize>> = vec![Vec::new(); rings.len()];
    let mut exteriors = Vec::new();
    for (ring, outer) in enclosing.into_iter().enumerate() {
        match outer {
            Some(outer) => holes[outer].push(ring),
            None => exteriors.push(ring),
        }
    }
    exteriors
        .into_iter()
        .map(|ring| (ring, std::mem::take(&mut holes[ring])))
        .collect()
}

pub fn linear_area(ring: &[Coord]) -> f64 {
    signed_linear_area(ring).abs()
}

fn signed_linear_area(ring: &[Coord]) -> f64 {
    // gdal's OGRSimpleCurve::get_LinearArea before it takes the absolute value
    let count = ring.len();
    if count < 2 {
        return 0.0;
    }
    let mut sum = ring[0].x * (ring[1].y - ring[count - 1].y);
    for index in 1..count - 1 {
        sum += ring[index].x * (ring[index + 1].y - ring[index - 1].y);
    }
    sum += ring[count - 1].x * (ring[0].y - ring[count - 2].y);
    0.5 * sum
}

fn envelope_contains(outer: &Envelope, inner: &Envelope) -> bool {
    outer.min_x <= inner.min_x
        && outer.min_y <= inner.min_y
        && outer.max_x >= inner.max_x
        && outer.max_y >= inner.max_y
}

fn point_in_ring(ring: &[Coord], point: Coord) -> bool {
    // gdal's OGRLinearRing::isPointInRing, a crossing count that leaves points on the boundary undecided
    if ring.len() < 4 {
        return false;
    }
    let mut crossings = 0;
    for pair in ring.windows(2) {
        let (x1, y1) = (pair[1].x - point.x, pair[1].y - point.y);
        let (x2, y2) = (pair[0].x - point.x, pair[0].y - point.y);
        if ((y1 > 0.0) && (y2 <= 0.0)) || ((y2 > 0.0) && (y1 <= 0.0)) {
            let intersection = (x1 * y2 - x2 * y1) / (y2 - y1);
            if intersection > 0.0 {
                crossings += 1;
            }
        }
    }
    crossings % 2 == 1
}

fn point_on_ring_boundary(ring: &[Coord], point: Coord) -> bool {
    // gdal's OGRLinearRing::isPointOnRingBoundary, an exact collinearity test
    if ring.len() < 4 {
        return false;
    }
    ring.windows(2).any(|pair| {
        let (dx1, dy1) = (point.x - pair[1].x, point.y - pair[1].y);
        let (dx2, dy2) = (point.x - pair[0].x, point.y - pair[0].y);
        if dx1 * dy2 - dx2 * dy1 != 0.0 || (dx1 == dx2 && dy1 == dy2) {
            return false;
        }
        let (dx_segment, dy_segment) = (pair[1].x - pair[0].x, pair[1].y - pair[0].y);
        let along = dx2 * dx_segment + dy2 * dy_segment;
        along >= 0.0 && along <= dx_segment * dx_segment + dy_segment * dy_segment
    })
}

fn inside_at_first_probe_off_boundary(
    outer: &[Coord],
    mut probes: impl Iterator<Item = Coord>,
) -> Option<bool> {
    probes
        .find(|&probe| !point_on_ring_boundary(outer, probe))
        .map(|probe| point_in_ring(outer, probe))
}

fn ring_inside(inner: &[Coord], outer: &[Coord]) -> bool {
    // gdal's organizePolygons tries the next vertex, then segment middles, while a probe lies on the outer ring
    if !point_on_ring_boundary(outer, inner[0]) {
        return point_in_ring(outer, inner[0]);
    }
    let vertices = inner
        .windows(2)
        .filter(|pair| pair[0] != pair[1])
        .map(|pair| pair[1]);
    if let Some(inside) = inside_at_first_probe_off_boundary(outer, vertices) {
        return inside;
    }
    let middles = inner
        .windows(2)
        .filter(|pair| pair[0] != pair[1])
        .map(|pair| Coord::new((pair[0].x + pair[1].x) / 2.0, (pair[0].y + pair[1].y) / 2.0));
    // gdal's organizePolygons leaves a ring whose every probe lies on the other ring outside it
    inner.len() > 2 && inside_at_first_probe_off_boundary(outer, middles) == Some(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn square(min: f64, max: f64, clockwise: bool) -> Vec<Coord> {
        let mut ring = vec![
            Coord::new(min, min),
            Coord::new(max, min),
            Coord::new(max, max),
            Coord::new(min, max),
            Coord::new(min, min),
        ];
        if clockwise {
            ring.reverse();
        }
        ring
    }

    #[test]
    fn a_hole_wound_like_its_shell_still_nests_in_it() {
        let polygons = organize_polygons(vec![square(2.0, 4.0, true), square(0.0, 10.0, true)]);
        assert_eq!(
            polygons,
            vec![vec![square(0.0, 10.0, true), square(2.0, 4.0, true)]]
        );
    }

    #[test]
    fn a_ring_of_three_points_leaves_every_ring_its_own_polygon() {
        let short = vec![
            Coord::new(5.0, 5.0),
            Coord::new(6.0, 5.0),
            Coord::new(5.0, 5.0),
        ];
        let polygons = organize_polygons(vec![
            square(0.0, 10.0, true),
            square(2.0, 4.0, false),
            short.clone(),
        ]);
        assert_eq!(
            polygons,
            vec![
                vec![square(0.0, 10.0, true)],
                vec![square(2.0, 4.0, false)],
                vec![short]
            ]
        );
    }

    #[test]
    fn a_ring_touching_itself_around_a_hole_splits_into_shell_and_hole() {
        // esri writes a hole touching its shell as one ring that visits the touching vertex twice
        let touching = vec![
            Coord::new(0.0, 0.0),
            Coord::new(0.0, 10.0),
            Coord::new(10.0, 10.0),
            Coord::new(10.0, 0.0),
            Coord::new(5.0, 0.0),
            Coord::new(6.0, 3.0),
            Coord::new(4.0, 3.0),
            Coord::new(5.0, 0.0),
            Coord::new(0.0, 0.0),
        ];
        let island = square(20.0, 21.0, true);
        let polygons = organize_polygons(vec![touching, island.clone()]);
        let hole = vec![
            Coord::new(5.0, 0.0),
            Coord::new(6.0, 3.0),
            Coord::new(4.0, 3.0),
            Coord::new(5.0, 0.0),
        ];
        let shell = vec![
            Coord::new(0.0, 0.0),
            Coord::new(0.0, 10.0),
            Coord::new(10.0, 10.0),
            Coord::new(10.0, 0.0),
            Coord::new(5.0, 0.0),
            Coord::new(0.0, 0.0),
        ];
        assert_eq!(polygons, vec![vec![island], vec![shell, hole]]);
    }

    #[test]
    fn a_loop_wound_like_its_shell_stays_in_the_ring() {
        let doubled = vec![
            Coord::new(0.0, 0.0),
            Coord::new(0.0, 10.0),
            Coord::new(10.0, 10.0),
            Coord::new(10.0, 0.0),
            Coord::new(5.0, 0.0),
            Coord::new(4.0, 3.0),
            Coord::new(6.0, 3.0),
            Coord::new(5.0, 0.0),
            Coord::new(0.0, 0.0),
        ];
        let island = square(20.0, 21.0, true);
        let polygons = organize_polygons(vec![doubled.clone(), island.clone()]);
        assert_eq!(polygons, vec![vec![doubled], vec![island]]);
    }

    #[test]
    fn a_figure_eight_of_two_lobes_stays_one_ring() {
        let lobes = vec![
            Coord::new(0.0, 0.0),
            Coord::new(0.0, 2.0),
            Coord::new(2.0, 2.0),
            Coord::new(2.0, 0.0),
            Coord::new(4.0, 0.0),
            Coord::new(4.0, -2.0),
            Coord::new(2.0, -2.0),
            Coord::new(2.0, 0.0),
            Coord::new(0.0, 0.0),
        ];
        let polygons = organize_polygons(vec![lobes.clone(), square(10.0, 11.0, true)]);
        assert_eq!(polygons.len(), 2);
        assert_eq!(polygons[0], vec![lobes]);
    }
}
