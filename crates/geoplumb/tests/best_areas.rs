use geoplumb::caps::ValueKind;
use geoplumb::elements::{BestAreas, BestAreasGoal, CogSrc};
use geoplumb::{Bbox, Chunk, Crs, Engine, Graph, WindowReq};
use terrano_core::{CogParams, Raster, SampleFormat, write_cog};

const WEST: f64 = 300_000.0;
const NORTH: f64 = 200_000.0;

struct Scores {
    epsg: u32,
    cell: f64,
    side: usize,
    score: fn(usize, usize) -> u8,
}

impl Scores {
    async fn sizes_of_areas(
        &self,
        lowest_score: f64,
        smallest_square_metres: f64,
    ) -> geoplumb::Result<Vec<f64>> {
        let crs = Crs::from_epsg(self.epsg).unwrap();
        let Scores { cell, side, .. } = *self;
        let values = (0..side * side)
            .map(|index| f64::from((self.score)(index % side, index / side)))
            .collect();
        let raster = Raster::from_vec(side, side, values, cell, f64::NAN).unwrap();
        let params = CogParams {
            geo_keys: crs.geo_keys().unwrap().unwrap(),
            origin_x: WEST,
            origin_y: NORTH,
            pixel_width: cell,
            pixel_height: cell,
            format: SampleFormat::U8,
            nodata: None,
            ..CogParams::default()
        };
        let mut file = Vec::new();
        write_cog(&raster, &params, &mut file).unwrap();
        let source = CogSrc::open(&*file.leak(), ValueKind::Continuous, None).unwrap();
        let length = side as f64 * cell;
        let region = Bbox::new(WEST, NORTH - length, WEST + length, NORTH).expand(5.0 * cell);
        let mut graph = Graph::new();
        let scores = graph.add_source(Box::new(source));
        let goal = BestAreasGoal::LowestScore(lowest_score);
        let element = BestAreas::new(crs, region, smallest_square_metres, goal);
        let areas = graph.add_transform(scores, Box::new(element));
        let engine = Engine::new(graph, 256 << 20)?;
        let request = WindowReq {
            bbox: region,
            resolution: cell,
            time: None,
        };
        let found = engine
            .pull(areas, request)
            .await
            .and_then(Chunk::into_vector)?;
        let size = |feature: &geoplumb::VectorFeature| feature.properties["square_metres"].as_f64();
        Ok(found
            .features
            .iter()
            .map(|area| size(area).unwrap())
            .collect())
    }
}

#[tokio::test]
async fn cells_past_the_edge_of_a_byte_raster_are_no_area() {
    let zeros = Scores {
        epsg: 32632,
        cell: 10.0,
        side: 40,
        score: |_, _| 0,
    };
    let sizes = zeros.sizes_of_areas(0.0, 100.0).await.unwrap();
    assert_eq!(sizes, [160_000.0]);
}

#[tokio::test]
async fn sizes_are_in_square_metres_in_a_crs_in_feet() {
    let in_feet = Scores {
        epsg: 2263,
        cell: 10.0,
        side: 40,
        score: |_, _| 1,
    };
    let square_metres = 1600.0 * (10.0f64 * 1200.0 / 3937.0).powi(2);
    let sizes = in_feet.sizes_of_areas(1.0, 14_000.0).await.unwrap();
    assert_eq!(sizes.len(), 1);
    assert!((sizes[0] - square_metres).abs() < 1e-6, "{sizes:?}");
    assert!(in_feet.sizes_of_areas(1.0, 15_000.0).await.is_err());
}

#[tokio::test]
async fn an_area_of_exactly_the_smallest_size_counts() {
    // 0.81 over 0.3 x 0.3 comes out above 9
    let nine_cells = Scores {
        epsg: 32632,
        cell: 0.3,
        side: 20,
        score: |column, row| u8::from((5..8).contains(&column) && (5..8).contains(&row)),
    };
    assert_eq!(nine_cells.sizes_of_areas(1.0, 0.81).await.unwrap().len(), 1);
    assert!(nine_cells.sizes_of_areas(1.0, 0.82).await.is_err());
}

#[tokio::test]
async fn outlines_with_too_many_corners_are_refused() {
    let chessboard = Scores {
        epsg: 32632,
        cell: 10.0,
        side: 560,
        score: |column, row| ((column + row) % 2) as u8,
    };
    let refusal = chessboard.sizes_of_areas(1.0, 100.0).await.unwrap_err();
    assert!(refusal.to_string().contains("corners"), "{refusal}");
}
