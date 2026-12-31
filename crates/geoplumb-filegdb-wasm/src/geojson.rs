use geoplumb_filegdb::{Error, FileGdbTable, Geometry, Position, Row, Shape};
use serde::Serialize;

// chromium refuses strings past 512 MB
const FULL_TEXT_BYTES: usize = 8 << 20;

pub struct FeatureText {
    pub table: FileGdbTable,
    written_rows: usize,
}

fn write_json(value: &impl Serialize, out: &mut Vec<u8>) {
    serde_json::to_writer(out, value).expect("a number or a text becomes json");
}

fn write_list<T>(items: &[T], out: &mut Vec<u8>, write_item: impl Fn(&T, &mut Vec<u8>)) {
    out.push(b'[');
    for (index, item) in items.iter().enumerate() {
        if index > 0 {
            out.push(b',');
        }
        write_item(item, out);
    }
    out.push(b']');
}

fn polygons_of(geometry: Geometry) -> Result<Vec<Vec<Vec<Position>>>, String> {
    Ok(match geometry {
        Geometry::Polygon(rings) => vec![rings],
        Geometry::MultiPolygon(polygons) => polygons,
        Geometry::Triangle(ring) => vec![vec![ring]],
        Geometry::Tin(triangles) => triangles.into_iter().map(|ring| vec![ring]).collect(),
        // multipatches of several kinds of parts are the only collections
        Geometry::GeometryCollection(members) => members
            .into_iter()
            .map(polygons_of)
            .collect::<Result<Vec<_>, _>>()?
            .concat(),
        other => {
            return Err(format!(
                "a {} has no polygons",
                other.ogr_name().to_lowercase()
            ));
        }
    })
}

fn write_geometry(shape: Shape, out: &mut Vec<u8>) -> Result<(), String> {
    let has_z = shape.has_z;
    let position = |position: &Position, out: &mut Vec<u8>| {
        out.push(b'[');
        write_json(&position.x, out);
        out.push(b',');
        write_json(&position.y, out);
        if has_z && position.z.is_finite() {
            out.push(b',');
            write_json(&position.z, out);
        }
        out.push(b']');
    };
    let path = |positions: &Vec<Position>, out: &mut Vec<u8>| write_list(positions, out, position);
    let polygon = |rings: &Vec<Vec<Position>>, out: &mut Vec<u8>| write_list(rings, out, path);
    let mut typed = |name: &str, write_coordinates: &dyn Fn(&mut Vec<u8>)| {
        out.extend(format!("{{\"type\":\"{name}\",\"coordinates\":").bytes());
        write_coordinates(out);
        out.push(b'}');
    };
    match shape.geometry {
        Geometry::Point(point) if point.x.is_nan() || point.y.is_nan() => out.extend(b"null"),
        Geometry::Point(point) => typed("Point", &|out| position(&point, out)),
        Geometry::MultiPoint(points) if points.is_empty() => out.extend(b"null"),
        Geometry::MultiPoint(points) => typed("MultiPoint", &|out| path(&points, out)),
        Geometry::LineString(points) => typed("LineString", &|out| path(&points, out)),
        Geometry::MultiLineString(lines) if lines.is_empty() => out.extend(b"null"),
        Geometry::MultiLineString(lines) => {
            typed("MultiLineString", &|out| write_list(&lines, out, path));
        }
        surface => match polygons_of(surface)? {
            polygons if polygons.is_empty() => out.extend(b"null"),
            polygons => typed("MultiPolygon", &|out| write_list(&polygons, out, polygon)),
        },
    }
    Ok(())
}

impl FeatureText {
    pub fn new(table: FileGdbTable) -> FeatureText {
        FeatureText {
            table,
            written_rows: 0,
        }
    }

    fn write_feature(&self, row: Row, out: &mut Vec<u8>) -> Result<(), Error> {
        out.extend(
            format!(
                "{{\"type\":\"Feature\",\"id\":{},\"geometry\":",
                row.object_id
            )
            .bytes(),
        );
        match row.shape {
            None => out.extend(b"null"),
            Some(shape) => {
                let straight = shape.straightened_by_default_step()?.unwrap_or(shape);
                write_geometry(straight, out)
                    .map_err(|e| Error(format!("feature {}: {e}", row.object_id)))?;
            }
        }
        out.extend(b",\"properties\":{");
        let mut separator = "";
        if let Some(name) = self.table.rows.object_id_field() {
            write_json(&name, out);
            out.extend(format!(":{}", row.object_id).bytes());
            separator = ",";
        }
        for (field, value) in self.table.fields.iter().zip(row.values) {
            if field.ogr_type() == "Binary" {
                continue;
            }
            let Some(value) = value.json() else {
                continue;
            };
            out.extend(separator.bytes());
            write_json(&field.name, out);
            out.push(b':');
            write_json(&value, out);
            separator = ",";
        }
        out.extend(b"}}");
        Ok(())
    }

    pub fn next_features(&mut self) -> Result<Option<String>, Error> {
        if self.written_rows == self.table.rows.count() {
            return Ok(None);
        }
        let mut text = vec![b'['];
        while self.written_rows < self.table.rows.count() && text.len() < FULL_TEXT_BYTES {
            if text.len() > 1 {
                text.push(b',');
            }
            self.write_feature(self.table.rows.read(self.written_rows)?, &mut text)?;
            self.written_rows += 1;
        }
        text.push(b']');
        Ok(Some(String::from_utf8(text).expect("json text is utf-8")))
    }
}
