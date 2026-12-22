use std::f64::consts::PI;

use geoplumb::elements::vector::VecSrc;
use geoplumb::elements::{DxfDrawing, read_dxf};
use geoplumb::{Crs, Source};
use serde_json::{Value, json};
use topoi_core::geojson::{Feature, FeatureGeometry, FeatureId};
use topoi_core::{Coord, Polygon};

fn groups(lines: &str) -> Vec<(i32, &str)> {
    lines
        .lines()
        .map(str::trim_start)
        .filter(|line| !line.is_empty())
        .map(|line| {
            let (code, value) = line.split_once(' ').unwrap_or((line, ""));
            (code.parse().unwrap(), value)
        })
        .collect()
}

fn section(name: &str, body: &str) -> String {
    format!("0 SECTION\n2 {name}\n{body}\n0 ENDSEC\n")
}

fn read_bytes(bytes: &[u8]) -> geoplumb::Result<DxfDrawing> {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("drawing.dxf");
    std::fs::write(&path, bytes).unwrap();
    read_dxf(&path)
}

fn read_sections(sections: &str) -> geoplumb::Result<DxfDrawing> {
    let text: String = groups(&format!("{sections}0 EOF"))
        .into_iter()
        .map(|(code, value)| format!("{code:3}\n{value}\n"))
        .collect();
    read_bytes(text.as_bytes())
}

fn read_entities(entities: &str) -> geoplumb::Result<DxfDrawing> {
    read_sections(&section("ENTITIES", entities))
}

fn read_with_blocks(blocks: &str, entities: &str) -> geoplumb::Result<DxfDrawing> {
    let sections = [
        section("HEADER", "9 $ACADVER\n1 AC1015"),
        section("BLOCKS", blocks),
        section("ENTITIES", entities),
    ];
    read_sections(&sections.concat())
}

fn features(drawing: geoplumb::Result<DxfDrawing>) -> Vec<Feature> {
    drawing.unwrap().layer.collection.features
}

fn only_geometry(drawing: geoplumb::Result<DxfDrawing>) -> FeatureGeometry {
    let mut features = features(drawing);
    assert_eq!(features.len(), 1);
    features.remove(0).geometry.unwrap()
}

fn error(drawing: geoplumb::Result<DxfDrawing>) -> String {
    match drawing {
        Ok(_) => panic!("the drawing was read"),
        Err(error) => error.to_string(),
    }
}

fn line(geometry: &FeatureGeometry) -> &[Coord] {
    match geometry {
        FeatureGeometry::LineString(line) => line.coords(),
        other => panic!("{other:?} is not a line"),
    }
}

fn polygons(geometry: &FeatureGeometry) -> Vec<&Polygon> {
    match geometry {
        FeatureGeometry::Polygon(polygon) => vec![polygon],
        FeatureGeometry::MultiPolygon(polygons) => polygons.polygons().iter().collect(),
        other => panic!("{other:?} is not polygonal"),
    }
}

fn point(geometry: &FeatureGeometry) -> Coord {
    match geometry {
        FeatureGeometry::Point(point) => point.0,
        other => panic!("{other:?} is not a point"),
    }
}

#[track_caller]
fn assert_near(actual: &[Coord], expected: &[(f64, f64)]) {
    let near = |(actual, expected): (&Coord, &(f64, f64))| {
        (actual.x - expected.0).abs() < 1e-9 && (actual.y - expected.1).abs() < 1e-9
    };
    assert!(
        actual.len() == expected.len() && actual.iter().zip(expected).all(near),
        "{actual:?} is not {expected:?}"
    );
}

#[test]
fn an_entity_gives_gdals_fields_and_null_where_the_file_has_no_value() {
    let drawing = read_entities(
        "0 POINT\n5 2A\n67 1\n8 Walls\n6 DASHED\n100 AcDbEntity\n100 AcDbPoint\n10 1.5\n20 2.5\n30 9
         0 TEXT\n8 Labels\n10 3\n20 4\n1 %%uDoor 90%%d",
    )
    .unwrap();
    let names: Vec<&str> = drawing
        .layer
        .ogr_field_types
        .iter()
        .map(|(name, _)| name.as_str())
        .collect();
    assert_eq!(
        names,
        [
            "Layer",
            "PaperSpace",
            "SubClasses",
            "Linetype",
            "EntityHandle",
            "Text"
        ]
    );
    let features = &drawing.layer.collection.features;
    let expected = [
        json!({"Layer": "Walls", "PaperSpace": true, "SubClasses": "AcDbEntity:AcDbPoint",
               "Linetype": "DASHED", "EntityHandle": "2A", "Text": null}),
        json!({"Layer": "Labels", "PaperSpace": null, "SubClasses": null,
               "Linetype": null, "EntityHandle": null, "Text": "Door 90°"}),
    ];
    for (feature, expected) in features.iter().zip(&expected) {
        let properties: Value = feature.properties.clone().into_iter().collect();
        assert_eq!(&properties, expected);
    }
    assert_eq!(
        point(features[0].geometry.as_ref().unwrap()),
        Coord::new(1.5, 2.5)
    );
    assert_eq!(features.len(), 2);
}

#[test]
fn bulges_draw_the_arc_on_their_side_in_both_directions() {
    // a bulge b turns counterclockwise by 4 atan(b), so its arc rises b times half the chord off the right of it
    for (end, bulge) in [
        ((4.0, 0.0), 1.0),
        ((4.0, 0.0), 2.0),
        ((4.0, 0.0), -2.0),
        ((-4.0, 0.0), 2.0),
        ((0.0, 4.0), 3.0),
        ((0.0, -4.0), 3.0),
        ((0.0, 4.0), -3.0),
        ((3.0, 2.0), 0.4),
    ] {
        let geometry = only_geometry(read_entities(&format!(
            "0 LWPOLYLINE\n90 2\n10 0\n20 0\n42 {bulge}\n10 {}\n20 {}",
            end.0, end.1
        )));
        let coords = line(&geometry);
        assert_near(&[coords[0], coords[coords.len() - 1]], &[(0.0, 0.0), end]);
        let right_reach =
            |coord: &Coord| (coord.x * end.1 - coord.y * end.0) / f64::hypot(end.0, end.1);
        let farthest = coords
            .iter()
            .map(right_reach)
            .max_by(|a, b| a.abs().total_cmp(&b.abs()))
            .unwrap();
        let sagitta = bulge * f64::hypot(end.0, end.1) / 2.0;
        assert!(
            (farthest - sagitta).abs() < 0.001 * sagitta.abs(),
            "bulge {bulge} to {end:?} reaches {farthest} and not {sagitta}"
        );
    }
}

#[test]
fn a_closed_polyline_ends_at_its_first_vertex() {
    let geometry = only_geometry(read_entities(
        "0 POLYLINE\n66 1\n70 1\n0 VERTEX\n10 0\n20 0\n0 VERTEX\n10 2\n20 0\n0 VERTEX\n10 2\n20 1\n0 SEQEND",
    ));
    assert_near(
        line(&geometry),
        &[(0.0, 0.0), (2.0, 0.0), (2.0, 1.0), (0.0, 0.0)],
    );
}

#[test]
fn an_extrusion_along_minus_z_mirrors_an_arc() {
    let geometry = only_geometry(read_entities(
        "0 ARC\n10 5\n20 1\n40 2\n50 0\n51 90\n210 0\n220 0\n230 -1",
    ));
    let coords = line(&geometry);
    assert_eq!(coords.len(), 24);
    assert_near(
        &[coords[0], coords[coords.len() - 1]],
        &[(-5.0, 3.0), (-7.0, 1.0)],
    );
}

#[test]
fn an_arc_past_a_full_turn_keeps_its_sweep() {
    let geometry = only_geometry(read_entities("0 ARC\n10 0\n20 0\n40 1\n50 270\n51 -180"));
    let length: f64 = line(&geometry)
        .windows(2)
        .map(|pair| pair[0].distance_to(&pair[1]))
        .sum();
    assert!((length - 1.5 * PI).abs() < 0.01, "{length}");
}

#[test]
fn an_ellipse_arc_follows_its_parameters() {
    let geometry = only_geometry(read_entities(&format!(
        "0 ELLIPSE\n10 1\n20 1\n11 0\n21 4\n40 0.5\n41 0\n42 {}",
        PI / 2.0
    )));
    let coords = line(&geometry);
    assert_near(
        &[coords[0], coords[coords.len() - 1]],
        &[(-1.0, 1.0), (1.0, 5.0)],
    );
}

#[test]
fn a_thick_circle_is_two_bases_and_two_walls() {
    let geometry = only_geometry(read_entities("0 CIRCLE\n10 0\n20 0\n30 1\n40 1\n39 3"));
    let areas: Vec<f64> = polygons(&geometry)
        .iter()
        .map(|polygon| polygon.area())
        .collect();
    assert_eq!(areas.len(), 4);
    assert!((areas[0] - PI).abs() < 0.01 && areas[0] == areas[1]);
    assert!(areas[2..].iter().all(|area| area.abs() < 1e-12));
}

const POLYFACE: &str = "0 POLYLINE\n66 1\n70 64\n71 4\n72 2
    0 VERTEX\n10 0\n20 0\n70 192\n0 VERTEX\n10 2\n20 0\n70 192
    0 VERTEX\n10 2\n20 1\n70 192\n0 VERTEX\n10 0\n20 1\n30 5\n70 192
    0 VERTEX\n70 128\n71 1\n72 2\n73 -3";

#[test]
fn a_polyface_mesh_gives_its_faces() {
    let geometry = only_geometry(read_entities(&format!(
        "{POLYFACE}\n0 VERTEX\n70 128\n71 1\n72 3\n73 4\n0 SEQEND"
    )));
    let faces = polygons(&geometry);
    assert_eq!(faces.len(), 2);
    assert_near(
        faces[0].exterior().coords(),
        &[(0.0, 0.0), (2.0, 0.0), (2.0, 1.0), (0.0, 0.0)],
    );
}

#[test]
fn a_polyface_corner_the_mesh_lacks_fails_naming_it() {
    let message = error(read_entities(&format!(
        "{POLYFACE}\n0 VERTEX\n70 128\n71 1\n72 3\n73 9\n0 SEQEND"
    )));
    assert!(
        message.contains("a face at corner 9 and 4 corners"),
        "{message}"
    );
}

#[test]
fn a_polygon_mesh_gives_its_quads_and_the_smoothed_ones_when_smoothed() {
    let vertex = |x: i32, y: i32, flags: i32| format!("0 VERTEX\n10 {x}\n20 {y}\n70 {flags}\n");
    let mesh: String = (0..3)
        .flat_map(|x| (0..2).map(move |y| (x, y)))
        .map(|(x, y)| vertex(x, y, 64))
        .collect();
    let geometry = only_geometry(read_entities(&format!(
        "0 POLYLINE\n66 1\n70 16\n71 3\n72 2\n{mesh}0 SEQEND"
    )));
    let areas: Vec<f64> = polygons(&geometry)
        .iter()
        .map(|polygon| polygon.area())
        .collect();
    assert_eq!(areas, [1.0, 1.0]);

    let frame: String = (0..4).map(|x| vertex(x, 9, 80)).collect();
    let smooth: String = [(0, 0), (0, 2), (2, 0), (2, 2)]
        .map(|(x, y)| vertex(x, y, 72))
        .concat();
    let geometry = only_geometry(read_entities(&format!(
        "0 POLYLINE\n66 1\n70 20\n71 2\n72 2\n73 2\n74 2\n75 6\n{frame}{smooth}0 SEQEND"
    )));
    assert_eq!(polygons(&geometry)[0].area(), 4.0);
}

#[test]
fn a_closed_spline_stays_on_its_curve_past_unclamped_knots() {
    let corners = [(0.0, 0.0), (4.0, 0.0), (4.0, 4.0), (0.0, 4.0)];
    let control_points: String = (0..7)
        .map(|index| corners[index % 4])
        .map(|(x, y)| format!("10 {x}\n20 {y}\n"))
        .collect();
    let knots: String = (0..11).map(|knot| format!("40 {}\n", knot - 3)).collect();
    let geometry = only_geometry(read_entities(&format!(
        "0 SPLINE\n70 11\n71 3\n72 11\n73 7\n{knots}{control_points}"
    )));
    let coords = line(&geometry);
    assert_eq!(coords.len(), 56);
    // a uniform cubic starts at a sixth of its first and third control points and two thirds of the second
    let start = (4.0 * 4.0 / 6.0 + 4.0 / 6.0, 4.0 / 6.0);
    assert_near(&[coords[0], coords[55]], &[start, start]);
}

#[test]
fn a_spline_without_knots_runs_from_its_first_control_point_to_its_last() {
    let geometry = only_geometry(read_entities(
        "0 SPLINE\n71 2\n10 0\n20 0\n10 1\n20 2\n10 2\n20 0",
    ));
    let coords = line(&geometry);
    assert_near(&[coords[0], coords[23]], &[(0.0, 0.0), (2.0, 0.0)]);
    let highest = coords.iter().map(|coord| coord.y).fold(0.0, f64::max);
    assert!((highest - 1.0).abs() < 0.01, "{highest}");
}

#[test]
fn a_hatch_cuts_its_inner_boundary_out() {
    let square = |min: f64, max: f64| {
        format!(
            "92 2\n72 0\n73 1\n93 4\n10 {min}\n20 {min}\n10 {max}\n20 {min}\n10 {max}\n20 {max}\n10 {min}\n20 {max}\n97 0\n"
        )
    };
    let features = features(read_entities(&format!(
        "0 HATCH\n10 0\n20 0\n30 0\n2 ANSI31\n70 0\n71 0\n91 2\n{}{}75 0\n76 1\n98 1\n10 5\n20 5",
        square(0.0, 10.0),
        square(2.0, 4.0)
    )));
    assert_eq!(features[0].properties["Text"], json!("ANSI31"));
    let hatch = polygons(features[0].geometry.as_ref().unwrap());
    assert_eq!((hatch.len(), hatch[0].interiors().len()), (1, 1));
    assert_eq!(hatch[0].area(), 96.0);
}

#[test]
fn a_hatch_joins_lines_arcs_and_a_spline_written_before_autocad_2010() {
    // that release writes no fit point count after the spline's control points
    let geometry = only_geometry(read_entities(
        "0 HATCH\n2 SOLID\n70 1\n91 1\n92 1\n93 4
         72 4\n94 2\n73 0\n74 0\n95 6\n96 3\n40 0\n40 0\n40 0\n40 1\n40 1\n40 1\n10 0\n20 0\n10 1\n20 0\n10 2\n20 0
         72 1\n10 2\n20 0\n11 2\n21 2
         72 2\n10 1\n20 2\n40 1\n50 0\n51 180\n73 1
         72 1\n10 0\n20 0\n11 0\n21 2
         97 1\n330 5F\n75 0\n76 1",
    ));
    let area = polygons(&geometry)[0].area();
    assert!((area - (4.0 + PI / 2.0)).abs() < 0.01, "{area}");
}

#[test]
fn a_hatch_boundary_that_does_not_close_stays_lines() {
    let geometry = only_geometry(read_entities(
        "0 HATCH\n2 SOLID\n91 1\n92 1\n93 2\n72 1\n10 0\n20 0\n11 1\n21 0\n72 1\n10 1\n20 0\n11 1\n21 1\n97 0",
    ));
    assert!(matches!(geometry, FeatureGeometry::MultiLineString(_)));
}

#[test]
fn a_solid_joins_its_corners_in_z_order_and_a_triangle_may_leave_the_fourth_out() {
    let geometry = only_geometry(read_entities(
        "0 SOLID\n10 0\n20 0\n11 2\n21 0\n12 0\n22 1\n13 2\n23 1",
    ));
    assert_eq!(polygons(&geometry)[0].area(), 2.0);
    let geometry = only_geometry(read_entities("0 SOLID\n10 5\n20 5\n11 7\n21 5\n12 5\n22 6"));
    assert_near(
        polygons(&geometry)[0].exterior().coords(),
        &[(5.0, 5.0), (7.0, 5.0), (5.0, 6.0), (5.0, 5.0)],
    );
}

#[test]
fn a_wipeout_follows_its_boundary_without_the_image_corner() {
    let image = "0 WIPEOUT\n10 10\n20 20\n11 4\n21 0\n12 0\n22 2\n13 1\n23 1";
    let geometry = only_geometry(read_entities(&format!(
        "{image}\n71 2\n91 4\n14 0\n24 0\n14 0.5\n24 0\n14 0\n24 0.5\n14 0\n24 0"
    )));
    assert_near(
        polygons(&geometry)[0].exterior().coords(),
        &[(12.0, 21.0), (14.0, 21.0), (12.0, 20.0), (12.0, 21.0)],
    );
    let geometry = only_geometry(read_entities(&format!(
        "{image}\n71 1\n91 2\n14 -0.5\n24 -0.5\n14 0.5\n24 0.5"
    )));
    assert_eq!(polygons(&geometry)[0].area(), 8.0);
}

#[test]
fn an_mline_gives_a_line_for_each_element() {
    let vertex = |x: i32| {
        format!(
            "11 {x}\n21 0\n31 0\n12 1\n22 0\n32 0\n13 0\n23 1\n33 0\n74 2\n41 0\n41 0\n75 0\n74 2\n41 -2\n41 0\n75 0\n"
        )
    };
    let geometry = only_geometry(read_entities(&format!(
        "0 MLINE\n71 1\n72 2\n73 2\n{}{}",
        vertex(0),
        vertex(5)
    )));
    let FeatureGeometry::MultiLineString(lines) = geometry else {
        panic!("{geometry:?} is not a multiline");
    };
    assert_near(lines.linestrings()[0].coords(), &[(0.0, 0.0), (5.0, 0.0)]);
    assert_near(lines.linestrings()[1].coords(), &[(0.0, -2.0), (5.0, -2.0)]);
}

#[test]
fn long_mtext_joins_its_chunks_before_its_formatting_goes() {
    let features = features(read_entities(
        "0 MTEXT\n10 1\n20 2\n3 {\\fAr\n3 ial|b0;Pump\n1  station}\\P",
    ));
    assert_eq!(features[0].properties["Text"], json!("Pump station"));
}

const SYMBOL: &str = "0 BLOCK\n2 Symbol\n10 1\n20 1
    0 LINE\n8 0\n10 1\n20 1\n11 2\n21 1
    0 LINE\n8 0\n10 1\n20 1\n11 1\n21 3
    0 TEXT\n8 0\n6 ByBlock\n10 2\n20 1\n1 A
    0 ATTDEF\n8 0\n10 1\n20 1\n1 unset\n2 TAG
    0 ENDBLK\n";

#[test]
fn an_insert_places_its_block_and_keeps_texts_and_attributes_apart() {
    let features = features(read_with_blocks(
        SYMBOL,
        "0 INSERT\n5 7F\n8 Pipes\n66 1\n2 SYMBOL\n10 10\n20 20\n41 2\n42 3\n50 90
         0 ATTRIB\n8 Tags\n5 80\n10 11\n20 21\n1 P-101\n2 TAG
         0 SEQEND",
    ));
    let texts: Vec<&Value> = features
        .iter()
        .map(|feature| &feature.properties["Text"])
        .collect();
    assert_eq!(texts, [&json!(null), &json!("A"), &json!("P-101")]);
    let Some(FeatureGeometry::MultiLineString(lines)) = &features[0].geometry else {
        panic!("{:?} is not a multiline", features[0].geometry);
    };
    assert_near(
        lines.linestrings()[0].coords(),
        &[(10.0, 20.0), (10.0, 22.0)],
    );
    assert_near(
        lines.linestrings()[1].coords(),
        &[(10.0, 20.0), (4.0, 20.0)],
    );
    assert_near(
        &[point(features[1].geometry.as_ref().unwrap())],
        &[(10.0, 22.0)],
    );
    assert_eq!(features[1].properties["Layer"], json!("Pipes"));
    assert_eq!(features[1].properties["EntityHandle"], json!("7F"));
    assert_eq!(
        point(features[2].geometry.as_ref().unwrap()),
        Coord::new(11.0, 21.0)
    );
    assert_eq!(features[2].properties["Layer"], json!("Tags"));
}

#[test]
fn an_insert_array_repeats_its_block_and_counts_zero_rows_as_one() {
    let block = "0 BLOCK\n2 Dot\n0 POINT\n10 0\n20 0\n0 ENDBLK";
    let features = features(read_with_blocks(
        block,
        "0 INSERT\n2 Dot\n10 1\n20 1\n70 3\n71 0\n44 5\n45 7\n50 90",
    ));
    let points: Vec<Coord> = features
        .iter()
        .map(|feature| point(feature.geometry.as_ref().unwrap()))
        .collect();
    assert_near(&points, &[(1.0, 1.0), (1.0, 6.0), (1.0, 11.0)]);
}

#[test]
fn a_nested_insert_keeps_its_attributes_and_the_base_point_of_its_block() {
    let blocks = format!(
        "{SYMBOL}0 BLOCK\n2 Sheet\n10 100\n20 0
         0 INSERT\n66 1\n2 Symbol\n10 105\n20 0\n0 ATTRIB\n10 106\n20 1\n1 P-7\n2 TAG\n0 SEQEND
         0 ENDBLK"
    );
    let features = features(read_with_blocks(&blocks, "0 INSERT\n2 Sheet\n10 0\n20 0"));
    let attribute = features
        .iter()
        .find(|feature| feature.properties["Text"] == json!("P-7"))
        .unwrap();
    assert_eq!(
        point(attribute.geometry.as_ref().unwrap()),
        Coord::new(6.0, 1.0)
    );
    assert_eq!(features.len(), 3);
}

#[test]
fn a_mirrored_insert_of_a_mirrored_insert_lands_where_autocad_puts_it() {
    let blocks = "0 BLOCK\n2 Dot\n0 POINT\n10 1\n20 0\n0 ENDBLK
        0 BLOCK\n2 Sheet\n10 10\n20 0\n0 INSERT\n2 Dot\n10 -12\n20 0\n230 -1\n0 ENDBLK";
    let geometry = only_geometry(read_with_blocks(blocks, "0 INSERT\n2 Sheet\n10 0\n20 0"));
    assert_eq!(point(&geometry), Coord::new(1.0, 0.0));
}

#[test]
fn a_fill_inside_another_fill_of_a_block_is_no_hole() {
    let solid = |min: i32, max: i32| {
        format!(
            "0 SOLID\n10 {min}\n20 {min}\n11 {max}\n21 {min}\n12 {min}\n22 {max}\n13 {max}\n23 {max}\n"
        )
    };
    let blocks = format!("0 BLOCK\n2 Badge\n{}{}0 ENDBLK", solid(0, 10), solid(4, 6));
    let geometry = only_geometry(read_with_blocks(&blocks, "0 INSERT\n2 Badge\n10 0\n20 0"));
    let areas: Vec<f64> = polygons(&geometry)
        .iter()
        .map(|polygon| polygon.area())
        .collect();
    assert_eq!(areas, [100.0, 4.0]);
}

#[test]
fn a_block_inside_itself_fails_naming_the_blocks() {
    let blocks = "0 BLOCK\n2 A\n0 INSERT\n2 B\n0 ENDBLK\n0 BLOCK\n2 B\n0 INSERT\n2 A\n0 ENDBLK";
    let message = error(read_with_blocks(blocks, "0 INSERT\n2 A"));
    assert!(
        message.contains("block A is inserted inside itself, through A, B"),
        "{message}"
    );
}

#[test]
fn blocks_that_multiply_past_the_limit_fail() {
    let mut blocks = "0 BLOCK\n2 L0\n0 TEXT\n1 x\n0 ENDBLK\n".to_string();
    for level in 1..12 {
        let insert = format!("0 INSERT\n2 L{}\n", level - 1);
        blocks += &format!("0 BLOCK\n2 L{level}\n{}0 ENDBLK\n", insert.repeat(10));
    }
    let message = error(read_with_blocks(&blocks, "0 INSERT\n2 L11"));
    assert!(message.contains("takes more than 2 GiB"), "{message}");
}

#[test]
fn blocks_nested_past_the_limit_fail() {
    let mut blocks = "0 BLOCK\n2 L0\n0 POINT\n10 0\n20 0\n0 ENDBLK\n".to_string();
    for level in 1..200 {
        blocks += &format!(
            "0 BLOCK\n2 L{level}\n0 INSERT\n2 L{}\n0 ENDBLK\n",
            level - 1
        );
    }
    let inserted = |level: usize| read_with_blocks(&blocks, &format!("0 INSERT\n2 L{level}"));
    assert_eq!(features(inserted(127)).len(), 1);
    let message = error(inserted(199));
    assert!(message.contains("more than 128 blocks deep"), "{message}");
}

#[test]
fn entities_geoplumb_does_not_read_are_counted() {
    let drawing = read_entities(
        "0 VIEWPORT\n10 0\n20 0\n0 3DSOLID\n5 1\n0 3DSOLID\n5 2\n0 INSERT\n2 Gone\n0 POINT\n10 1\n20 1",
    )
    .unwrap();
    assert_eq!(
        drawing.skipped_text().unwrap(),
        "2 3DSOLID, 1 INSERT of the missing block GONE, 1 VIEWPORT"
    );
    assert_eq!(drawing.layer.collection.features.len(), 1);
}

#[test]
fn a_dimension_draws_its_block_at_the_offset_of_a_clone() {
    let block =
        "0 BLOCK\n2 *D1\n0 LINE\n10 0\n20 0\n11 5\n21 0\n0 MTEXT\n10 2\n20 1\n1 5.0\n0 ENDBLK";
    let features = features(read_with_blocks(
        block,
        "0 DIMENSION\n5 9\n8 Dims\n2 *D1\n10 0\n20 0\n12 0\n22 100",
    ));
    assert_near(
        line(features[0].geometry.as_ref().unwrap()),
        &[(0.0, 100.0), (5.0, 100.0)],
    );
    assert_eq!(features[1].properties["Text"], json!("5.0"));
    assert_eq!(features[1].properties["EntityHandle"], json!("9"));
}

#[test]
fn a_dimension_in_a_block_finds_its_own_block_later_in_the_file() {
    let blocks = "0 BLOCK\n2 Plan\n0 DIMENSION\n2 *D1\n10 0\n20 0\n0 ENDBLK
        0 BLOCK\n2 *D1\n0 LINE\n10 0\n20 0\n11 5\n21 0\n0 ENDBLK";
    let geometry = only_geometry(read_with_blocks(blocks, "0 INSERT\n2 Plan\n10 1\n20 0"));
    assert_near(line(&geometry), &[(1.0, 0.0), (6.0, 0.0)]);
}

#[test]
fn a_dimension_without_a_block_draws_its_lines_arrows_and_length() {
    let features = features(read_entities(
        "0 DIMENSION\n10 0\n20 5\n11 5\n21 5\n13 10\n23 0\n14 0\n24 0\n1 <> mm
         1001 ACAD\n1000 DSTYLE\n1002 {\n1070 41\n1040 1.0\n1070 271\n1070 1\n1002 }",
    ));
    let Some(FeatureGeometry::MultiLineString(lines)) = &features[0].geometry else {
        panic!("{:?} is not a multiline", features[0].geometry);
    };
    assert_near(lines.linestrings()[0].coords(), &[(0.0, 5.0), (10.0, 5.0)]);
    assert_near(
        lines.linestrings()[1].coords(),
        &[(0.0, 0.0625), (0.0, 5.18)],
    );
    let arrow = polygons(features[1].geometry.as_ref().unwrap())[0];
    assert!(arrow.exterior().coords().contains(&Coord::new(0.0, 5.0)));
    assert!((arrow.area() - 1.0 / 6.0).abs() < 1e-12);
    assert_eq!(features[3].properties["Text"], json!("10.0 mm"));
    assert_eq!(features.len(), 4);
}

#[test]
fn a_flipped_leader_runs_on_under_its_text_against_its_direction() {
    let features = features(read_entities(
        "0 LEADER\n71 0\n73 0\n74 1\n41 2\n10 0\n20 0\n10 3\n20 0\n211 0\n221 1\n231 0
         1001 ACAD\n1000 DSTYLE\n1002 {\n1070 77\n1070 1\n1070 147\n1040 0.5\n1002 }",
    ));
    assert_near(
        line(features[0].geometry.as_ref().unwrap()),
        &[(0.0, 0.0), (3.0, 0.0), (3.0, -2.5)],
    );
}

#[test]
fn a_spline_leader_passes_through_its_vertices() {
    let features = features(read_entities(
        "0 LEADER\n71 0\n72 1\n73 3\n10 0\n20 0\n10 2\n20 2\n10 4\n20 0\n10 6\n20 1",
    ));
    let coords = line(features[0].geometry.as_ref().unwrap());
    assert_eq!(coords.len(), 48);
    for vertex in [(0.0, 0.0), (2.0, 2.0), (4.0, 0.0), (6.0, 1.0)] {
        let nearest = coords
            .iter()
            .map(|coord| coord.distance_to(&Coord::new(vertex.0, vertex.1)))
            .fold(f64::INFINITY, f64::min);
        assert!(nearest < 0.1, "{vertex:?} is {nearest} off the line");
    }
}

#[test]
fn a_multileader_gives_its_line_arrow_and_text() {
    let features = features(read_entities(
        "0 MULTILEADER\n5 33\n8 Notes\n170 1\n291 1\n42 1
         300 CONTEXT_DATA{\n40 1\n12 12\n22 1\n304 Valve \\~ 3
         302 LEADER{\n10 8\n20 0\n11 1\n21 0\n40 2
         304 LEADER_LINE{\n10 0\n20 0\n305 }\n303 }\n301 }",
    ));
    let Some(FeatureGeometry::MultiLineString(lines)) = &features[0].geometry else {
        panic!("{:?} is not a multiline", features[0].geometry);
    };
    assert_near(lines.linestrings()[0].coords(), &[(1.0, 0.0), (8.0, 0.0)]);
    assert_near(lines.linestrings()[1].coords(), &[(8.0, 0.0), (10.0, 0.0)]);
    assert_eq!(polygons(features[1].geometry.as_ref().unwrap()).len(), 1);
    assert_eq!(features[2].properties["Text"], json!("Valve   3"));
    assert_eq!(
        point(features[2].geometry.as_ref().unwrap()),
        Coord::new(12.0, 1.0)
    );
}

fn binary_dxf(text: &str, one_byte_codes: bool) -> Vec<u8> {
    let mut bytes = b"AutoCAD Binary DXF\r\n\x1a\0".to_vec();
    for (code, value) in groups(text) {
        match (one_byte_codes, u8::try_from(code)) {
            (true, Ok(code)) => bytes.push(code),
            (true, Err(_)) => bytes.extend([&[255], &(code as u16).to_le_bytes()[..]].concat()),
            (false, _) => bytes.extend((code as u16).to_le_bytes()),
        }
        match code {
            10..60 | 210..240 | 1040 => {
                bytes.extend(value.parse::<f64>().unwrap().to_le_bytes());
            }
            60..80 | 1070 => bytes.extend(value.parse::<i16>().unwrap().to_le_bytes()),
            90..100 => bytes.extend(value.parse::<i32>().unwrap().to_le_bytes()),
            290..300 => bytes.push(value.parse().unwrap()),
            310..320 => bytes.extend([2, 0xff, 0]),
            _ => bytes.extend([value.as_bytes(), b"\0"].concat()),
        }
    }
    bytes
}

#[test]
fn a_binary_dxf_reads_like_the_text_one() {
    let text = section(
        "ENTITIES",
        "0 LWPOLYLINE\n5 1F\n8 Roads\n310 FF00\n90 3\n70 1\n10 -1.25\n20 2\n42 0.5\n10 3\n20 4e-3\n10 5\n20 5
         0 LINE\n62 -3\n290 1\n10 0\n20 0.1\n11 7\n21 1e300\n1070 4\n1040 2.5",
    );
    let expected = features(read_sections(&text));
    for one_byte_codes in [true, false] {
        let read = features(read_bytes(&binary_dxf(&text, one_byte_codes)));
        assert_eq!(read.len(), 2);
        for (read, expected) in read.iter().zip(&expected) {
            assert_eq!(read.geometry, expected.geometry);
            assert_eq!(read.properties, expected.properties);
        }
    }
}

#[test]
fn entities_after_tables_without_a_section_line_are_read() {
    let sections = format!(
        "{}2 ENTITIES\n0 POINT\n10 1\n20 2\n0 ENDSEC\n",
        section("TABLES", "0 TABLE\n2 LAYER\n0 ENDTAB")
    );
    assert_eq!(features(read_sections(&sections)).len(), 1);
}

#[test]
fn broken_files_fail_naming_the_line() {
    let truncated = b"0\nSECTION\n2\nENTITIES\n0\nPOINT\n10\n1\n20\n2\n";
    assert!(error(read_bytes(truncated)).contains("ends inside its ENTITIES section"));
    let message = error(read_entities("0 POINT\n10 1,5\n20 2"));
    assert!(
        message.contains("line 7: group 10 value \"1,5\" is not a number"),
        "{message}"
    );
    let message = error(read_bytes(b"0\nSECTION\n2\nENTITIES\nPOINT\n10\n"));
    assert!(
        message.contains("line 5: \"POINT\" is not a group code"),
        "{message}"
    );
    assert!(error(read_sections(&section("HEADER", ""))).contains("no ENTITIES section"));
    assert!(error(read_bytes(b"0\nHEADER\n")).contains("does not start with a dxf SECTION"));
}

#[test]
fn a_dxf_source_serves_its_features_in_the_crs_of_the_layer() {
    let drawing = read_entities("0 LINE\n10 500000\n20 5000000\n11 500100\n21 5000050").unwrap();
    let source = VecSrc::from_dxf(drawing, Crs::from_epsg(32633).unwrap()).unwrap();
    let extent = source.extent().unwrap();
    assert_eq!(
        [extent.min_x, extent.min_y, extent.max_x, extent.max_y],
        [500000.0, 5000000.0, 500100.0, 5000050.0]
    );
}

#[test]
fn feature_ids_count_the_features_gdal_reads_from_0() {
    let features = features(read_entities(
        "0 3DSOLID\n5 1\n0 POINT\n10 1\n20 1\n0 INSERT\n2 Gone\n0 POINT\n10 2\n20 2",
    ));
    let ids: Vec<Option<FeatureId>> = features.iter().map(|feature| feature.id.clone()).collect();
    assert_eq!(ids, [0, 1].map(|id| Some(FeatureId::from(id))));
}
