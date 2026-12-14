use topoi_core::geojson::FeatureGeometry;
use topoi_core::{Coord, LineString, MultiLineString, MultiPoint, Point, Polygon, Ring};

use super::super::objects::{
    arc_line, ellipse_polygon, ordered_bounds, polygons_geometry, rectangle_polygon, text_point,
};
use super::map::{BlockCursor, MapFile, MapHeader};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SectionShape {
    Polyline,
    MultiPolyline,
    Region,
}

#[derive(Debug, Clone, Copy)]
enum ObjectKind {
    Symbol {
        leading_bytes: usize,
        trailing_bytes: usize,
    },
    Line,
    Sections(SectionShape),
    Arc,
    Text,
    Rectangle {
        rounded: bool,
    },
    Ellipse,
    MultiPoint,
    Collection,
}

// gdal's TABMAPFile::IsValidObjType, each uncompressed type code with the object it holds, the compressed code is one less
const OBJECT_KINDS: [(u8, ObjectKind); 20] = [
    (
        0x02,
        ObjectKind::Symbol {
            leading_bytes: 0,
            trailing_bytes: 1,
        },
    ),
    (0x05, ObjectKind::Line),
    (0x08, ObjectKind::Sections(SectionShape::Polyline)),
    (0x0b, ObjectKind::Arc),
    (0x0e, ObjectKind::Sections(SectionShape::Region)),
    (0x11, ObjectKind::Text),
    (0x14, ObjectKind::Rectangle { rounded: false }),
    (0x17, ObjectKind::Rectangle { rounded: true }),
    (0x1a, ObjectKind::Ellipse),
    (0x26, ObjectKind::Sections(SectionShape::MultiPolyline)),
    // font symbols hold their shape, size, style, colour and angle before the point
    (
        0x29,
        ObjectKind::Symbol {
            leading_bytes: 12,
            trailing_bytes: 1,
        },
    ),
    (
        0x2c,
        ObjectKind::Symbol {
            leading_bytes: 2,
            trailing_bytes: 2,
        },
    ),
    (0x2f, ObjectKind::Sections(SectionShape::Region)),
    (0x32, ObjectKind::Sections(SectionShape::MultiPolyline)),
    (0x35, ObjectKind::MultiPoint),
    (0x38, ObjectKind::Collection),
    (0x3e, ObjectKind::Sections(SectionShape::Region)),
    (0x41, ObjectKind::Sections(SectionShape::MultiPolyline)),
    (0x44, ObjectKind::MultiPoint),
    (0x47, ObjectKind::Collection),
];

#[derive(Debug, Clone, Copy)]
pub(super) struct ObjectType {
    kind: ObjectKind,
    compressed: bool,
    version: i32,
}

pub(super) fn object_type(code: u8) -> Option<ObjectType> {
    // gdal reads a none object, mitab's unknown type 0x3a and 0x3b, and an invalid type as no geometry
    let (uncompressed, kind) = OBJECT_KINDS
        .iter()
        .find(|(uncompressed, _)| code == *uncompressed || code == uncompressed - 1)?;
    // gdal's TAB_GEOM_GET_VERSION
    let version = match code {
        ..0x2e => 300,
        0x2e..0x34 => 450,
        0x34..0x3a => 650,
        _ => 800,
    };
    Some(ObjectType {
        kind: *kind,
        compressed: code != *uncompressed,
        version,
    })
}

fn coordinate_size(compressed: bool) -> usize {
    if compressed { 4 } else { 8 }
}

pub(super) fn read_geometry(
    map: &MapFile,
    (object_type, mut object): (ObjectType, BlockCursor),
) -> Result<Option<FeatureGeometry>, String> {
    let header = &map.header;
    let compressed = object_type.compressed;
    let geometry = match object_type.kind {
        ObjectKind::Symbol {
            leading_bytes,
            trailing_bytes,
        } => {
            object.skip(leading_bytes)?;
            let point = object.point(compressed)?;
            object.skip(trailing_bytes)?;
            FeatureGeometry::Point(Point(point))
        }
        ObjectKind::Line => {
            let points = vec![object.point(compressed)?, object.point(compressed)?];
            object.skip(1)?;
            FeatureGeometry::LineString(LineString::new(points))
        }
        ObjectKind::Sections(shape) => {
            return read_sections_object(map, object_type, shape, object);
        }
        ObjectKind::Arc => read_arc(header, &mut object, compressed)?,
        ObjectKind::Text => read_text(map, &mut object, compressed)?,
        ObjectKind::Rectangle { rounded } => {
            let corner = match (rounded, compressed) {
                (false, _) => (0, 0),
                (true, true) => (i32::from(object.i16()?), i32::from(object.i16()?)),
                (true, false) => (object.i32()?, object.i32()?),
            };
            let bounds = ordered_bounds(object.point(compressed)?, object.point(compressed)?);
            object.skip(2)?;
            // gdal's TABRectangle keeps half the corner diameters mapinfo stores
            let (corner_width, corner_height) = header.distance(corner.0, corner.1);
            FeatureGeometry::Polygon(rectangle_polygon(
                &bounds,
                corner_width / 2.0,
                corner_height / 2.0,
            ))
        }
        ObjectKind::Ellipse => {
            let polygon = ellipse_polygon(object.point(compressed)?, object.point(compressed)?);
            object.skip(2)?;
            FeatureGeometry::Polygon(polygon)
        }
        ObjectKind::MultiPoint => read_multipoint_object(map, object_type, object)?,
        ObjectKind::Collection => read_collection(map, object_type, object)?,
    };
    Ok(Some(geometry))
}

fn read_arc(
    header: &MapHeader,
    object: &mut BlockCursor,
    compressed: bool,
) -> Result<FeatureGeometry, String> {
    // gdal's TABMAPObjArc::ReadObj then TABArc::ReadGeometryFromMAPFile
    let stored_start = f64::from(object.i16()?) / 10.0;
    let stored_end = f64::from(object.i16()?) / 10.0;
    let ellipse_first = object.point(compressed)?;
    let ellipse_second = object.point(compressed)?;
    object.skip(2 * coordinate_size(compressed) + 1)?;
    // gdal's mitab reads the angles in end, start order in quadrants 2 and 4
    let (mut start, mut end) = match header.quadrant {
        0 | 1 | 3 => (stored_start, stored_end),
        _ => (stored_end, stored_start),
    };
    // gdal's mitab mirrors the angles about the y axis when the quadrant flips x
    if matches!(header.quadrant, 0 | 2 | 3) {
        let mirrored = |angle: f64| match angle <= 180.0 {
            true => 180.0 - angle,
            false => 540.0 - angle,
        };
        (start, end) = (mirrored(start), mirrored(end));
    }
    if matches!(header.quadrant, 0 | 3 | 4) {
        (start, end) = (360.0 - start, 360.0 - end);
    }
    arc_line(ellipse_first, ellipse_second, start, end).map(FeatureGeometry::LineString)
}

fn read_text(
    map: &MapFile,
    object: &mut BlockCursor,
    compressed: bool,
) -> Result<FeatureGeometry, String> {
    // gdal's TABMAPObjText::ReadObj then TABText::ReadGeometryFromMAPFile
    let string_offset = object.i32()?;
    let string_length = usize::try_from(object.i16()?)
        .map_err(|_| "a text object has a negative string length".to_string())?;
    object.skip(2)?;
    let angle = f64::from(object.i16()?) / 10.0;
    object.skip(8 + coordinate_size(compressed))?;
    let height = match compressed {
        true => i32::from(object.i16()?),
        false => object.i32()?,
    };
    object.skip(1)?;
    let first = object.point(compressed)?;
    let second = object.point(compressed)?;
    object.skip(1)?;
    // gdal's TABText fails a feature whose string runs past its coordinate blocks
    if string_length > 0 {
        map.coordinate_cursor(string_offset, (0, 0))?
            .skip(string_length)?;
    }
    let (_, height) = map.header.distance(0, height);
    Ok(FeatureGeometry::Point(Point(text_point(
        &ordered_bounds(first, second),
        height,
        angle,
    ))))
}

fn read_sections_object(
    map: &MapFile,
    object_type: ObjectType,
    shape: SectionShape,
    mut object: BlockCursor,
) -> Result<Option<FeatureGeometry>, String> {
    // gdal's TABMAPObjPLine::ReadObj
    let compressed = object_type.compressed;
    let coordinates_offset = object.i32()?;
    let coordinates_size = object.i32()? & 0x7fff_ffff;
    let section_count = match (shape, object_type.version) {
        (SectionShape::Polyline, _) => 1,
        (_, 800..) => {
            let count = object.i32()?;
            object.skip(33)?;
            count
        }
        _ => i32::from(object.i16()?),
    };
    if section_count < 0 {
        return Err(format!("invalid number of sections {section_count}"));
    }
    let origin = read_label_and_origin(&mut object, compressed)?;
    object.skip(match shape {
        SectionShape::Region => 2,
        _ => 1,
    })?;
    let mut coordinates = map.coordinate_cursor(coordinates_offset, origin)?;
    if shape == SectionShape::Polyline {
        // gdal's TABPolyline reads a single section line as the coordinate data size over the vertex size
        let point_count = coordinates_size as usize / coordinate_size(compressed);
        let points = read_points(&mut coordinates, compressed, point_count)?;
        return Ok(Some(FeatureGeometry::LineString(LineString::new(points))));
    }
    read_sections(
        &mut coordinates,
        shape,
        compressed,
        object_type.version,
        section_count,
    )
}

fn read_label_and_origin(object: &mut BlockCursor, compressed: bool) -> Result<(i32, i32), String> {
    // mapinfo stores the label point, then the origin of compressed coordinates, then the bounds
    if !compressed {
        object.skip(24)?;
        return Ok((0, 0));
    }
    object.skip(4)?;
    let origin = (object.i32()?, object.i32()?);
    object.skip(8)?;
    Ok(origin)
}

fn read_points(
    coordinates: &mut BlockCursor,
    compressed: bool,
    count: usize,
) -> Result<Vec<Coord>, String> {
    (0..count).map(|_| coordinates.point(compressed)).collect()
}

struct Section {
    vertex_count: usize,
    hole_count: usize,
    vertex_offset: usize,
}

fn read_sections(
    coordinates: &mut BlockCursor,
    shape: SectionShape,
    compressed: bool,
    version: i32,
    section_count: i32,
) -> Result<Option<FeatureGeometry>, String> {
    // gdal's TABMAPCoordBlock::ReadCoordSecHdrs, whose data offsets count each header as 24 or 28 bytes
    let header_size: i64 = if version >= 450 { 28 } else { 24 };
    let headers_size = header_size * i64::from(section_count);
    let mut sections = Vec::new();
    let mut vertex_total = 0;
    for index in 0..section_count {
        let invalid = |what: &str| format!("invalid {what} for section {index}");
        let vertex_count = match version {
            450.. => coordinates.i32()?,
            _ => i32::from(coordinates.i16()?),
        };
        let hole_count = match version {
            800.. => coordinates.i32()?,
            _ => i32::from(coordinates.i16()?),
        };
        coordinates.skip(2 * coordinate_size(compressed))?;
        let data_offset = i64::from(coordinates.i32()?);
        let vertex_count =
            usize::try_from(vertex_count).map_err(|_| invalid("number of vertices"))?;
        let hole_count = usize::try_from(hole_count).map_err(|_| invalid("number of holes"))?;
        if data_offset < headers_size {
            return Err(invalid("data offset"));
        }
        sections.push(Section {
            vertex_count,
            hole_count,
            vertex_offset: ((data_offset - headers_size) / 8) as usize,
        });
        vertex_total += vertex_count;
    }
    if sections
        .iter()
        .any(|section| section.vertex_offset + section.vertex_count > vertex_total)
    {
        return Err("the vertices of the sections are not grouped together".to_string());
    }
    let points = read_points(coordinates, compressed, vertex_total)?;
    let section_points = |section: &Section| {
        points[section.vertex_offset..section.vertex_offset + section.vertex_count].to_vec()
    };
    if shape != SectionShape::Region {
        let mut lines: Vec<LineString> = sections
            .iter()
            .map(|section| LineString::new(section_points(section)))
            .collect();
        return Ok(match lines.len() {
            0 => None,
            1 => lines.pop().map(FeatureGeometry::LineString),
            _ => Some(FeatureGeometry::MultiLineString(MultiLineString::new(
                lines,
            ))),
        });
    }
    // gdal's TABRegion::ReadGeometryFromMAPFile follows each outer ring with as many holes as its header counts
    let mut polygons = Vec::new();
    let mut outer = 0;
    while outer < sections.len() {
        let hole_count = sections[outer].hole_count;
        let rings = sections.get(outer..=outer + hole_count).ok_or_else(|| {
            format!(
                "region section {outer} has {hole_count} holes but only {} sections follow it",
                sections.len() - outer - 1
            )
        })?;
        let mut rings = rings
            .iter()
            .map(|section| Ring::new(section_points(section)));
        let exterior = rings.next().expect("a polygon has its outer ring");
        polygons.push(Polygon::new(exterior, rings.collect()));
        outer += hole_count + 1;
    }
    Ok(polygons_geometry(polygons))
}

fn read_multipoint_object(
    map: &MapFile,
    object_type: ObjectType,
    mut object: BlockCursor,
) -> Result<FeatureGeometry, String> {
    // gdal's TABMAPObjMultiPoint::ReadObj
    let compressed = object_type.compressed;
    let coordinates_offset = object.i32()?;
    let point_count = usize::try_from(object.i32()?)
        .map_err(|_| "a multipoint has a negative number of points".to_string())?;
    // mapinfo stores 15 unknown bytes, 33 more from version 800 on, then the symbol and one unknown byte
    object.skip(match object_type.version {
        800.. => 15 + 33 + 2,
        _ => 15 + 2,
    })?;
    let origin = read_label_and_origin(&mut object, compressed)?;
    let mut coordinates = map.coordinate_cursor(coordinates_offset, origin)?;
    let points = read_points(&mut coordinates, compressed, point_count)?;
    Ok(multipoint(points))
}

fn multipoint(points: Vec<Coord>) -> FeatureGeometry {
    FeatureGeometry::MultiPoint(MultiPoint::new(points.into_iter().map(Point).collect()))
}

fn read_collection(
    map: &MapFile,
    object_type: ObjectType,
    mut object: BlockCursor,
) -> Result<FeatureGeometry, String> {
    // gdal's TABMAPObjCollection::ReadObj then TABCollection::ReadGeometryFromMAPFile
    let compressed = object_type.compressed;
    let version = object_type.version;
    let coordinates_offset = object.i32()?;
    let point_count = object.i32()?;
    let region_size = object.i32()?;
    let polyline_size = object.i32()?;
    let (region_sections, polyline_sections) = match version {
        800.. => (object.i32()?, object.i32()?),
        _ => (i32::from(object.i16()?), i32::from(object.i16()?)),
    };
    // mapinfo counts two bytes more per section than a region or polyline holds
    let consistent =
        |sections: i32, size: i32| (0..=i32::MAX / 2).contains(&sections) && size >= 2 * sections;
    let point_count = usize::try_from(point_count)
        .ok()
        .filter(|_| consistent(region_sections, region_size))
        .filter(|_| consistent(polyline_sections, polyline_size))
        .ok_or("a collection has invalid part counts or sizes")?;
    if version >= 800 && object.u8()? != 4 {
        return Err("byte 29 of a version 800 collection header is not 4".to_string());
    }
    // mapinfo stores 15 unknown bytes, the multipoint symbol, one unknown byte and the pens and brush of the parts
    object.skip(20)?;
    let origin = match compressed {
        true => {
            let origin = (object.i32()?, object.i32()?);
            object.skip(8)?;
            origin
        }
        false => {
            object.skip(16)?;
            (0, 0)
        }
    };
    let mut members = Vec::new();
    if region_sections == 0 && polyline_sections == 0 && point_count == 0 {
        return Ok(FeatureGeometry::GeometryCollection(members));
    }
    let mut coordinates = map.coordinate_cursor(coordinates_offset, origin)?;
    // gdal reads each part as a version 450 object, or version 800 in a version 800 collection
    let part_version = if version >= 800 { 800 } else { 450 };
    // collection parts start with their label point and bounds
    let part_header_size = 3 * coordinate_size(compressed);
    let parts = [
        (SectionShape::Region, region_sections),
        (SectionShape::MultiPolyline, polyline_sections),
    ];
    for (shape, section_count) in parts {
        if section_count == 0 {
            continue;
        }
        // version 800 parts start with their section count, which gdal reads only inside a CPLAssert that release builds drop
        let section_count_size = if version >= 800 { 4 } else { 0 };
        coordinates.skip(section_count_size + part_header_size)?;
        let part = read_sections(
            &mut coordinates,
            shape,
            compressed,
            part_version,
            section_count,
        )?;
        members.extend(part);
    }
    if point_count > 0 {
        coordinates.skip(part_header_size)?;
        let points = read_points(&mut coordinates, compressed, point_count)?;
        members.push(multipoint(points));
    }
    Ok(FeatureGeometry::GeometryCollection(members))
}
