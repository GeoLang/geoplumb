use geoplumb::caps::ValueKind;
use geoplumb::elements::{Connectedness, MOST_PATCH_POINTS, PatchSettings, Patches, RasterSrc};
use geoplumb::{Bbox, Crs, Engine, Error, Graph, VectorFeature, WindowReq};
use terrano_core::{BandedRaster, Raster};
use topoi_core::Polygon;
use topoi_core::geojson::FeatureGeometry;

const WEST: f64 = 400_000.0;
const NORTH: f64 = 5_200_000.0;
const CELL: f64 = 10.0;

const ALL_BY_SIDES: PatchSettings = PatchSettings {
    connectedness: Connectedness::Four,
    smallest_drawn_square_metres: 0.0,
    most_points: MOST_PATCH_POINTS,
};

struct Classes {
    columns: usize,
    rows: usize,
    class: fn(usize, usize) -> f64,
}

impl Classes {
    fn extent(&self) -> Bbox {
        let (width, height) = (self.columns as f64 * CELL, self.rows as f64 * CELL);
        Bbox::new(WEST, NORTH - height, WEST + width, NORTH)
    }

    async fn patches(&self, settings: PatchSettings) -> geoplumb::Result<Vec<VectorFeature>> {
        self.patches_in(32632, settings).await
    }

    async fn patches_in(
        &self,
        epsg: u32,
        settings: PatchSettings,
    ) -> geoplumb::Result<Vec<VectorFeature>> {
        let cells = 0..self.columns * self.rows;
        let cells = cells.map(|index| (self.class)(index % self.columns, index / self.columns));
        let raster = Raster::from_vec(self.columns, self.rows, cells.collect(), CELL, f64::NAN);
        let bands = BandedRaster::new(vec![raster.unwrap()]).unwrap();
        let crs = Crs::from_epsg(epsg).unwrap();
        let mut graph = Graph::new();
        let source = RasterSrc::new(bands, WEST, NORTH, crs.clone(), ValueKind::Categorical);
        let input = graph.add_source(Box::new(source));
        // the region goes past the raster on every side
        let region = self.extent().expand(3.0 * CELL);
        let element = Patches::new(crs, region, settings);
        let node = graph.add_transform(input, Box::new(element));
        let request = WindowReq {
            bbox: region,
            resolution: CELL,
            time: None,
        };
        let chunk = Engine::new(graph, 256 << 20)?.pull(node, request).await?;
        Ok(chunk.vector()?.features.clone())
    }
}

fn polygons(feature: &VectorFeature) -> &[Polygon] {
    match &feature.geometry {
        FeatureGeometry::Polygon(polygon) => std::slice::from_ref(polygon),
        FeatureGeometry::MultiPolygon(polygons) => polygons.polygons(),
        other => panic!("{other:?}"),
    }
}

fn drawn_square_metres(feature: &VectorFeature) -> f64 {
    let area = |ring: &topoi_core::Ring| {
        let doubled = ring.coords().windows(2);
        // the sum of products of utm coordinates has no digits left for centimetres
        let doubled = doubled.map(|ends| {
            let [(ax, ay), (bx, by)] = [&ends[0], &ends[1]].map(|at| (at.x - WEST, at.y - NORTH));
            ax * by - bx * ay
        });
        doubled.sum::<f64>().abs() / 2.0
    };
    let of_polygon = |polygon: &Polygon| {
        area(polygon.exterior()) - polygon.interiors().iter().map(area).sum::<f64>()
    };
    polygons(feature).iter().map(of_polygon).sum()
}

fn number(feature: &VectorFeature, property: &str) -> f64 {
    let value = &feature.properties[property];
    value
        .as_f64()
        .unwrap_or_else(|| panic!("{property}: {value}"))
}

#[tokio::test]
async fn a_patch_across_many_blocks_is_one_outline_with_its_holes() {
    // outlines are made in blocks of 512 cells
    let frame = Classes {
        columns: 1100,
        rows: 530,
        class: |column, row| {
            let is_inside = (5..1095).contains(&column) && (5..525).contains(&row);
            if is_inside { 2.0 } else { 1.0 }
        },
    };
    let features = frame.patches(ALL_BY_SIDES).await.unwrap();
    let [frame, inside] = &features[..] else {
        panic!("{} features", features.len());
    };
    assert_eq!(
        (number(frame, "value"), number(inside, "value")),
        (1.0, 2.0)
    );
    let inside_cells = 1090.0 * 520.0;
    assert_eq!(number(inside, "square_metres"), inside_cells * 100.0);
    assert_eq!(
        number(frame, "square_metres"),
        (1100.0 * 530.0 - inside_cells) * 100.0
    );
    assert_eq!(number(inside, "perimeter_metres"), 2.0 * 16100.0);
    // the inner side of the frame counts too
    assert_eq!(
        number(frame, "perimeter_metres"),
        2.0 * 16300.0 + 2.0 * 16100.0
    );
    assert!(frame.properties["nearest_metres"].is_null());
    for feature in [frame, inside] {
        let drawn = drawn_square_metres(feature);
        let measured = number(feature, "square_metres");
        assert!((drawn / measured - 1.0).abs() < 1e-6, "{drawn} {measured}");
    }
    let [ring] = polygons(frame) else {
        panic!("{:?}", frame.geometry);
    };
    assert_eq!(ring.interiors().len(), 1);
    assert_eq!(ring.exterior().coords().len(), 5);
}

#[tokio::test]
async fn cells_at_a_corner_are_one_patch_of_two_polygons_with_eight_neighbours() {
    let steps = Classes {
        columns: 4,
        rows: 4,
        class: |column, row| if column / 2 == row / 2 { 3.0 } else { f64::NAN },
    };
    let by_sides = steps.patches(ALL_BY_SIDES).await.unwrap();
    assert_eq!(by_sides.len(), 2);
    let diagonal = 2f64.sqrt() * CELL;
    assert!((number(&by_sides[0], "nearest_metres") - diagonal).abs() < 1e-9);
    let by_corners = PatchSettings {
        connectedness: Connectedness::Eight,
        ..ALL_BY_SIDES
    };
    let by_corners = steps.patches(by_corners).await.unwrap();
    assert_eq!(by_corners.len(), 1);
    assert_eq!(polygons(&by_corners[0]).len(), 2);
    assert_eq!(number(&by_corners[0], "square_metres"), 800.0);
    assert!((number(&by_corners[0], "shape_index") - 16.0 / (4.0 * 8f64.sqrt())).abs() < 1e-12);
}

#[tokio::test]
async fn small_patches_are_measured_and_not_drawn() {
    // 3 by 3 cells in the west, and single cells 5 and 8 columns east of them
    let squares = Classes {
        columns: 12,
        rows: 3,
        class: |column, row| match (column, row) {
            (0..3, _) | (7 | 10, 1) => 1.0,
            _ => f64::NAN,
        },
    };
    let larger = PatchSettings {
        smallest_drawn_square_metres: 500.0,
        ..ALL_BY_SIDES
    };
    let features = squares.patches(larger).await.unwrap();
    assert_eq!(features.len(), 1);
    // new york's plane has us feet
    let in_feet = squares.patches_in(2263, ALL_BY_SIDES).await.unwrap();
    let metres = 12.0 * CELL * 1200.0 / 3937.0;
    assert!((number(&in_feet[0], "perimeter_metres") - metres).abs() < 1e-6);
    assert_eq!(number(&features[0], "square_metres"), 900.0);
    assert_eq!(number(&features[0], "nearest_metres"), 50.0);
}

#[tokio::test]
async fn a_layer_refuses_outlines_over_the_most_points() {
    // the 4 corners of what is in the frame are those of its hole too
    let frame = Classes {
        columns: 6,
        rows: 600,
        class: |column, row| {
            // points are counted in strips of 256 rows, and the region has 3 rows above the raster
            let is_inside = (1..5).contains(&column) && row == 253;
            if is_inside { 2.0 } else { 1.0 }
        },
    };
    let with_most = |most_points: f64| PatchSettings {
        most_points,
        ..ALL_BY_SIDES
    };
    assert_eq!(frame.patches(with_most(8.0)).await.unwrap().len(), 2);
    let error = frame.patches(with_most(7.0)).await.unwrap_err();
    assert!(error.to_string().contains("more than 7 points"), "{error}");
}

#[tokio::test]
async fn a_corner_where_four_sides_meet_counts_as_two_points() {
    let squares = Classes {
        columns: 4,
        rows: 4,
        class: |column, row| if column / 2 == row / 2 { 3.0 } else { 4.0 },
    };
    // 4 corners of the raster, 4 where two squares meet its border and the middle twice
    let with_most = |most_points: f64| PatchSettings {
        most_points,
        ..ALL_BY_SIDES
    };
    assert_eq!(squares.patches(with_most(10.0)).await.unwrap().len(), 4);
    let error = squares.patches(with_most(9.0)).await.unwrap_err();
    assert!(error.to_string().contains("more than 9 points"), "{error}");
}

#[tokio::test]
async fn more_than_two_million_patches_are_refused() {
    let single_cells = Classes {
        columns: 1500,
        rows: 1500,
        class: |column, row| ((column + row) % 2) as f64,
    };
    let error = single_cells.patches(ALL_BY_SIDES).await.unwrap_err();
    let error = error.to_string();
    assert!(error.contains("has 2250000 patches"), "{error}");
}

#[test]
fn a_crs_without_ground_distances_is_refused() {
    for (crs, reason) in [
        (Crs::wgs84(), "longitude and latitude"),
        (Crs::web_mercator(), "web mercator"),
    ] {
        let raster = Raster::from_vec(2, 2, vec![1.0; 4], 1.0, f64::NAN).unwrap();
        let bands = BandedRaster::new(vec![raster]).unwrap();
        let mut graph = Graph::new();
        let source = RasterSrc::new(bands, 7.0, 47.0, crs.clone(), ValueKind::Categorical);
        let input = graph.add_source(Box::new(source));
        let region = Bbox::new(7.0, 45.0, 9.0, 47.0);
        graph.add_transform(input, Box::new(Patches::new(crs, region, ALL_BY_SIDES)));
        let Err(Error::InvalidGraph(error)) = Engine::new(graph, 1 << 20) else {
            panic!("{reason} was not refused");
        };
        assert!(error.contains(reason), "{error}");
    }
}
