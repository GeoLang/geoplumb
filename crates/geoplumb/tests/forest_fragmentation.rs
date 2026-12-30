use geoplumb::caps::ValueKind;
use geoplumb::element::Transform;
use geoplumb::elements::{Focal, FocalOp, ForestFragmentation, RasterSrc};
use geoplumb::{Bbox, Crs, Engine, Graph, WindowReq};
use terrano_core::{BandedRaster, ForestFragment, Raster};

const COLUMNS: usize = 300;
const ROWS: usize = 280;
const NORTH: f64 = 5_200_000.0;
const FOREST: f64 = 10.0;
const FIELD: f64 = 30.0;
const TOWN: f64 = 50.0;

fn class(column: usize, row: usize) -> f64 {
    match (column, row) {
        (60, 100) => FIELD,
        // the border is beside that of a chunk of 256 cells
        (0..258, _) => FOREST,
        _ if column % 4 == 0 => TOWN,
        _ => FIELD,
    }
}

async fn computed(element: Box<dyn Transform>, columns: std::ops::Range<usize>) -> Raster {
    let cells = (0..COLUMNS * ROWS).map(|index| class(index % COLUMNS, index / COLUMNS));
    let raster = Raster::from_vec(COLUMNS, ROWS, cells.collect(), 1.0, f64::NAN).unwrap();
    let bands = BandedRaster::new(vec![raster]).unwrap();
    let crs = Crs::from_epsg(32632).unwrap();
    let mut graph = Graph::new();
    let source = RasterSrc::new(bands, 0.0, NORTH, crs, ValueKind::Categorical);
    let input = graph.add_source(Box::new(source));
    let node = graph.add_transform(input, element);
    let request = WindowReq {
        bbox: Bbox::new(
            columns.start as f64,
            NORTH - ROWS as f64,
            columns.end as f64,
            NORTH,
        ),
        resolution: 1.0,
        time: None,
    };
    let chunk = Engine::new(graph, 64 << 20)
        .unwrap()
        .pull(node, request)
        .await;
    let bands = &chunk.unwrap().into_raster().unwrap().bands;
    bands.band(0).unwrap().to_raster().unwrap().into_owned()
}

#[tokio::test]
async fn forest_is_interior_perforated_or_an_edge_by_what_is_around_it() {
    let element = || Box::new(ForestFragmentation::new(vec![FOREST], 4));
    let fragments = computed(element(), 0..COLUMNS).await;
    for (column, row, fragment) in [
        (20, 50, ForestFragment::Interior),
        // the corner of the window is the hole
        (56, 96, ForestFragment::Perforated),
        (55, 96, ForestFragment::Interior),
        // 9, 8, 6 and 5 of 9 columns are forest
        (253, 50, ForestFragment::Interior),
        (254, 50, ForestFragment::Edge),
        (256, 50, ForestFragment::Edge),
        (257, 50, ForestFragment::Transitional),
        // windows at the border of the raster have fewer cells
        (0, 0, ForestFragment::Interior),
    ] {
        let found = fragments.get(row, column).unwrap();
        assert_eq!(
            found,
            f64::from(fragment as u8),
            "column {column} row {row}"
        );
    }
    for (column, row) in [(60, 100), (258, 50)] {
        let found = fragments.get(row, column).unwrap();
        assert!(
            fragments.is_nodata(found),
            "column {column} row {row}: {found}"
        );
    }
    let part = computed(element(), 100..200).await;
    for index in 0..100 * ROWS {
        let (column, row) = (index % 100, index / 100);
        let [of_part, of_whole] = [part.get(row, column), fragments.get(row, column + 100)];
        // NaN is not equal to itself
        assert_eq!(of_part.map(f64::to_bits), of_whole.map(f64::to_bits));
    }
}

#[tokio::test]
async fn diversity_nearby_is_that_of_the_shares_in_the_window() {
    // columns 268 to 274 have towns in 268 and 272, so 2 of 7
    let (town, field) = (2.0 / 7.0, 5.0 / 7.0);
    let shannon = -(town * f64::ln(town) + field * f64::ln(field));
    for (op, expected) in [
        (FocalOp::Richness, 2.0),
        (FocalOp::Shannon, shannon),
        (FocalOp::Simpson, 1.0 - town * town - field * field),
        (FocalOp::Pielou, shannon / f64::ln(2.0)),
    ] {
        let diversity = computed(Box::new(Focal::new(op, 3)), 0..COLUMNS).await;
        let found = diversity.get(100, 271).unwrap();
        assert!((found - expected).abs() < 1e-12, "{op:?}: {found}");
        let in_forest = if op == FocalOp::Richness { 1.0 } else { 0.0 };
        assert_eq!(diversity.get(100, 20), Some(in_forest), "{op:?}");
    }
}
