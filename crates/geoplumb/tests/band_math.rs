//! band math: an ndvi expression against a hand-computed reference, chunk
//! seam equality, comparisons and `where`, `log` and `exp`, nan
//! propagation, parse failures and the band count the expression demands of
//! its input link

use geoplumb::caps::{CapsPattern, CapsSet, Constraint, RasterPattern, SetField, ValueKind};
use geoplumb::element::Transform;
use geoplumb::elements::{BandMath, RasterSrc};
use geoplumb::{Bbox, Chunk, Crs, Engine, Error, Graph, RasterChunk, WindowReq};
use terrano_core::{BandedRaster, Raster};

const W: usize = 320;
const H: usize = 256;
// binary exact, so pixel-aligned windows survive outward alignment
const CELL: f64 = 1.0 / 1024.0;
const ORIGIN_X: f64 = 7.0;
const ORIGIN_Y: f64 = 47.0;

/// red and near infrared, both well away from zero so an ndvi denominator
/// never vanishes
fn band_value(band: usize, col: usize, row: usize) -> f64 {
    let (x, y) = (col as f64, row as f64);
    match band {
        0 => 0.2 + 0.1 * (x * 0.11).sin() * (y * 0.07).cos(),
        _ => 0.6 + 0.2 * ((x + y) * 0.05).sin(),
    }
}

fn ndvi(col: usize, row: usize) -> f64 {
    let (red, nir) = (band_value(0, col, row), band_value(1, col, row));
    (nir - red) / (nir + red)
}

fn src() -> RasterSrc {
    src_with(|_, _, _| false)
}

/// two bands, with `hole` naming the cells written as nodata
fn src_with(hole: impl Fn(usize, usize, usize) -> bool) -> RasterSrc {
    let bands: Vec<Raster> = (0..2)
        .map(|b| {
            let mut data = Vec::with_capacity(W * H);
            for row in 0..H {
                for col in 0..W {
                    data.push(if hole(b, col, row) {
                        f64::NAN
                    } else {
                        band_value(b, col, row)
                    });
                }
            }
            Raster::from_vec(W, H, data, CELL, f64::NAN).unwrap()
        })
        .collect();
    RasterSrc::new(
        BandedRaster::new(bands).unwrap(),
        ORIGIN_X,
        ORIGIN_Y,
        Crs::wgs84(),
        ValueKind::Continuous,
    )
}

fn window(px0: usize, py0: usize, px1: usize, py1: usize) -> Bbox {
    Bbox {
        min_x: ORIGIN_X + px0 as f64 * CELL,
        max_x: ORIGIN_X + px1 as f64 * CELL,
        max_y: ORIGIN_Y - py0 as f64 * CELL,
        min_y: ORIGIN_Y - py1 as f64 * CELL,
    }
}

async fn pull(expr: &str, source: RasterSrc, bbox: Bbox) -> RasterChunk {
    let mut g = Graph::new();
    let s = g.add_source(Box::new(source));
    let bm = g.add_transform(s, Box::new(BandMath::new(expr).unwrap()));
    let engine = Engine::new(g, 64 << 20).unwrap();
    engine
        .pull(
            bm,
            WindowReq {
                bbox,
                resolution: CELL,
                time: None,
            },
        )
        .await
        .unwrap()
        .into_raster()
        .unwrap()
}

#[tokio::test]
async fn ndvi_matches_the_hand_computed_reference() {
    let (px0, py0) = (16usize, 24usize);
    let (cols, rows) = (64usize, 48usize);
    let got = pull(
        "(b1 - b0) / (b1 + b0)",
        src(),
        window(px0, py0, px0 + cols, py0 + rows),
    )
    .await;

    assert_eq!(got.bands.band_count(), 1);
    assert_eq!((got.width(), got.height()), (cols, rows));
    let band = got.bands.band(0).unwrap().to_raster().unwrap();
    for row in 0..rows {
        for col in 0..cols {
            let want = ndvi(px0 + col, py0 + row);
            let a = band.data()[row * cols + col];
            assert!(
                (a - want).abs() < 1e-12,
                "cell ({col},{row}): got {a} vs reference {want}"
            );
        }
    }
}

#[test]
fn output_is_one_band_and_keeps_the_input_crs() {
    let mut g = Graph::new();
    let s = g.add_source(Box::new(src()));
    let bm = g.add_transform(s, Box::new(BandMath::new("b0 * 2 - b1").unwrap()));
    let engine = Engine::new(g, 64 << 20).unwrap();
    assert_eq!(engine.caps(s).raster().bands, 2);
    let caps = engine.caps(bm).raster();
    assert_eq!(caps.bands, 1);
    assert_eq!(caps.crs, Crs::wgs84());
}

/// raster identity demanding small tiles, so the same window comes back
/// stitched from many chunks instead of one
struct SmallChunks;

impl Transform for SmallChunks {
    fn identity(&self) -> String {
        "SmallChunks".into()
    }

    fn constraint(&self) -> Constraint {
        Constraint::Identity(CapsSet::one(CapsPattern::Raster(RasterPattern {
            chunk_px: SetField::one(16),
            ..RasterPattern::default()
        })))
    }

    fn plan(&self, out: &WindowReq) -> geoplumb::Result<WindowReq> {
        Ok(*out)
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> geoplumb::Result<Chunk> {
        Ok(Chunk::Raster(input.raster()?.crop_to(&out.bbox)))
    }
}

#[tokio::test]
async fn chunked_pull_matches_the_whole_window() {
    const EXPR: &str = "sqrt(abs(b1 - b0)) + min(b0, b1) / max(b0, b1)";
    // 5x4 tiles of 16 px once the chunk demand lands, one piece without it
    let bbox = window(32, 32, 112, 96);
    let whole = pull(EXPR, src(), bbox).await;

    let mut g = Graph::new();
    let s = g.add_source(Box::new(src()));
    let bm = g.add_transform(s, Box::new(BandMath::new(EXPR).unwrap()));
    g.add_transform(bm, Box::new(SmallChunks));
    let engine = Engine::new(g, 64 << 20).unwrap();
    assert_eq!(engine.caps(bm).raster().chunk_px, 16);
    let chunked = engine
        .pull(
            bm,
            WindowReq {
                bbox,
                resolution: CELL,
                time: None,
            },
        )
        .await
        .unwrap()
        .into_raster()
        .unwrap();

    assert_eq!((chunked.width(), chunked.height()), (80, 64));
    let bits = |c: &RasterChunk| {
        c.bands
            .band(0)
            .unwrap()
            .to_raster()
            .unwrap()
            .data()
            .iter()
            .map(|v| v.to_bits())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        bits(&chunked),
        bits(&whole),
        "chunked band math differs from the whole-window computation"
    );
}

#[test]
fn angles_are_radians_and_floor_goes_down() {
    let value = |expr: &str| BandMath::new(expr).unwrap().value(&[0.5]);
    assert_eq!(value("tan(b0)"), value("sin(b0) / cos(b0)"));
    assert!((value("atan(tan(b0))") - 0.5).abs() < 1e-15);
    assert!((value("sin(b0)") - 0.479_425_538_604_203).abs() < 1e-15);
    assert_eq!(value("floor(0 - b0)"), -1.0);
}

#[tokio::test]
async fn nan_propagates_through_every_operator() {
    // a nodata cell in the red band only, so min and max still have a
    // finite operand to prefer
    let hole = |band: usize, col: usize, row: usize| band == 0 && col == 40 && row == 30;
    let bbox = window(32, 24, 48, 40);
    let (hole_col, hole_row) = (8usize, 6usize);

    for expr in [
        "b0 + b1",
        "b0 * b1",
        "min(b0, b1)",
        "max(b0, b1)",
        "pow(b0, 0)",
        "-b0",
        "b0 < b1",
        "b0 <= b1",
        "b0 > b1",
        "b0 >= b1",
        "b0 == b1",
        "b0 != b1",
        "log(b0)",
        "exp(b0)",
        // the condition holds the nodata, so neither branch may answer
        "where(b0 > 0.1, b1, b1)",
        // and a nodata branch the condition did not pick still poisons it
        "where(b1 > 0.1, b1, b0)",
    ] {
        let got = pull(expr, src_with(hole), bbox).await;
        let band = got.bands.band(0).unwrap().to_raster().unwrap();
        let at = |col: usize, row: usize| band.data()[row * 16 + col];
        assert!(
            at(hole_col, hole_row).is_nan(),
            "{expr}: nodata cell came back as {}",
            at(hole_col, hole_row)
        );
        assert!(
            at(hole_col + 1, hole_row).is_finite(),
            "{expr}: nan leaked into the neighbouring cell"
        );
    }
}

#[test]
fn parse_failures_name_the_offending_token() {
    for (expr, needle) in [
        ("b0 % b1", "'%'"),
        ("(b0 + b1", "')'"),
        ("foo(b0)", "unknown function foo"),
        ("b0 + bx", "unknown name bx"),
        ("min(b0)", "min takes 2 arguments"),
        ("b0 b1", "trailing b1"),
        ("b0 = b1", "'='"),
        ("b0 ! b1", "'!'"),
        ("where(b0, b1)", "where takes 3 arguments"),
        ("b0 < ", "expression ends"),
    ] {
        let err = BandMath::new(expr)
            .err()
            .unwrap_or_else(|| panic!("{expr}"));
        let msg = err.to_string();
        assert!(msg.contains(needle), "{expr}: unexpected error {msg}");
    }
}

#[test]
fn a_band_the_source_lacks_fails_negotiation() {
    let mut g = Graph::new();
    let s = g.add_source(Box::new(src()));
    let bm = g.add_transform(s, Box::new(BandMath::new("b0 + b2").unwrap()));
    let err = Engine::new(g, 64 << 20)
        .err()
        .expect("two bands cannot feed an expression naming b2");
    match &err {
        Error::EmptyLink {
            upstream,
            downstream,
            detail,
        } => {
            assert_eq!((*upstream, *downstream), (s, bm));
            assert!(
                detail.contains("AtLeast(3)") && detail.contains("OneOf([2])"),
                "unexpected detail: {detail}"
            );
        }
        other => panic!("expected EmptyLink, got {other:?}"),
    }
}

#[test]
fn extra_source_bands_are_fine() {
    let three = BandedRaster::new(
        (0..3)
            .map(|_| Raster::from_vec(4, 4, vec![1.0; 16], CELL, f64::NAN).unwrap())
            .collect(),
    )
    .unwrap();
    let mut g = Graph::new();
    let s = g.add_source(Box::new(RasterSrc::new(
        three,
        ORIGIN_X,
        ORIGIN_Y,
        Crs::wgs84(),
        ValueKind::Continuous,
    )));
    let bm = g.add_transform(s, Box::new(BandMath::new("b0 + b1").unwrap()));
    let engine = Engine::new(g, 64 << 20).unwrap();
    assert_eq!(engine.caps(bm).raster().bands, 1);
}

/// pixel window the operator tests pull, small enough to walk twice over
const OP_WINDOW: (usize, usize, usize, usize) = (16, 24, 32, 24);

/// walks the pulled band against a reference over the same cells
async fn each_cell(expr: &str, source: RasterSrc, mut check: impl FnMut(usize, usize, f64)) {
    let (px0, py0, cols, rows) = OP_WINDOW;
    let got = pull(expr, source, window(px0, py0, px0 + cols, py0 + rows)).await;
    let band = got.bands.band(0).unwrap().to_raster().unwrap();
    assert_eq!((got.width(), got.height()), (cols, rows));
    for row in 0..rows {
        for col in 0..cols {
            check(px0 + col, py0 + row, band.data()[row * cols + col]);
        }
    }
}

type Comparison = fn(f64, f64) -> bool;

#[tokio::test]
async fn comparisons_against_a_threshold_match_the_reference() {
    // band 0 runs 0.1..0.3, so a threshold at 0.2 splits the window
    const THRESHOLD: f64 = 0.2;
    let cases: [(&str, Comparison); 4] = [
        ("<", |a, b| a < b),
        ("<=", |a, b| a <= b),
        (">", |a, b| a > b),
        (">=", |a, b| a >= b),
    ];
    for (symbol, compare) in cases {
        let (mut ones, mut zeroes) = (0, 0);
        each_cell(
            &format!("b0 {symbol} {THRESHOLD}"),
            src(),
            |col, row, got| {
                let want = if compare(band_value(0, col, row), THRESHOLD) {
                    ones += 1;
                    1.0
                } else {
                    zeroes += 1;
                    0.0
                };
                assert_eq!(got, want, "{symbol} at ({col},{row})");
            },
        )
        .await;
        assert!(ones > 0 && zeroes > 0, "{symbol}: the window split nothing");
    }
}

#[tokio::test]
async fn comparing_a_band_with_itself_pins_the_boundary_cases() {
    for (expr, want) in [
        ("b0 < b0", 0.0),
        ("b0 <= b0", 1.0),
        ("b0 > b0", 0.0),
        ("b0 >= b0", 1.0),
        ("b0 == b0", 1.0),
        ("b0 != b0", 0.0),
        // band 1 stays above band 0 everywhere
        ("b0 < b1", 1.0),
        ("b0 == b1", 0.0),
        ("b0 != b1", 1.0),
    ] {
        each_cell(expr, src(), |col, row, got| {
            assert_eq!(got, want, "{expr} at ({col},{row})");
        })
        .await;
    }
}

#[tokio::test]
async fn comparisons_bind_looser_than_arithmetic() {
    // parsed as (b0 + b1) > 0.7, not b0 + (b1 > 0.7)
    let (mut ones, mut zeroes) = (0, 0);
    each_cell("b0 + b1 > 0.7", src(), |col, row, got| {
        let want = if band_value(0, col, row) + band_value(1, col, row) > 0.7 {
            ones += 1;
            1.0
        } else {
            zeroes += 1;
            0.0
        };
        assert_eq!(got, want, "at ({col},{row})");
    })
    .await;
    assert!(ones > 0 && zeroes > 0, "the window split nothing");
}

#[tokio::test]
async fn where_takes_the_branch_the_condition_names() {
    each_cell("where(b0 < 0.2, b0, b1)", src(), |col, row, got| {
        let (red, nir) = (band_value(0, col, row), band_value(1, col, row));
        let want = if red < 0.2 { red } else { nir };
        assert_eq!(got, want, "at ({col},{row})");
    })
    .await;

    // any nonzero condition is true, zero alone is false
    for (expr, want_band) in [
        ("where(1, b0, b1)", 0),
        ("where(0, b0, b1)", 1),
        ("where(-3.5, b0, b1)", 0),
        ("where(0.0, b0, b1)", 1),
    ] {
        each_cell(expr, src(), |col, row, got| {
            assert_eq!(
                got,
                band_value(want_band, col, row),
                "{expr} at ({col},{row})"
            );
        })
        .await;
    }
}

#[tokio::test]
async fn log_and_exp_are_natural_and_invert_each_other() {
    each_cell("log(b0)", src(), |col, row, got| {
        let want = band_value(0, col, row).ln();
        assert!((got - want).abs() < 1e-15, "log at ({col},{row}): {got}");
    })
    .await;

    each_cell("exp(b1)", src(), |col, row, got| {
        let want = band_value(1, col, row).exp();
        assert!((got - want).abs() < 1e-15, "exp at ({col},{row}): {got}");
    })
    .await;

    each_cell("exp(log(b0))", src(), |col, row, got| {
        let want = band_value(0, col, row);
        assert!((got - want).abs() < 1e-15, "round trip at ({col},{row})");
    })
    .await;

    // log of a negative is nan, not an error, and it must not spread
    each_cell("log(0 - b0)", src(), |col, row, got| {
        assert!(got.is_nan(), "log of a negative at ({col},{row}): {got}");
    })
    .await;
}

#[test]
fn a_formula_nested_past_the_limit_is_refused() {
    let nested = |depth: usize| format!("{}b0{}", "(".repeat(depth), ")".repeat(depth));
    assert!(BandMath::new(&nested(90)).is_ok());
    let signs = format!("{}b0", "-".repeat(100_000));
    for formula in [nested(100_000), signs] {
        let refused = BandMath::new(&formula).err().unwrap().to_string();
        assert!(refused.contains("inside each other"), "{refused}");
    }
    let sum = vec!["b0"; 200].join(" + ");
    assert!(BandMath::new(&sum).is_ok());
}
