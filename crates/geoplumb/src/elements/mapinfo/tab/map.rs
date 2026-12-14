use topoi_core::Coord;

use super::super::coordsys::ProjectionInfo;
use super::geometry::{ObjectType, object_type};

// gdal's TAB_MIN_BLOCK_SIZE, the size of a version 300 header block
const MINIMUM_BLOCK_SIZE: usize = 512;
const OBJECT_BLOCK: u8 = 2;
const COORDINATE_BLOCK: u8 = 3;
const OBJECT_BLOCK_HEADER_SIZE: usize = 20;
const COORDINATE_BLOCK_HEADER_SIZE: usize = 8;

pub(super) struct MapHeader {
    pub(super) bounds: [i32; 4],
    point_count: i32,
    line_count: i32,
    region_count: i32,
    text_count: i32,
    pub(super) quadrant: u8,
    block_size: usize,
    x_scale: f64,
    y_scale: f64,
    x_displacement: f64,
    y_displacement: f64,
    x_precision: f64,
    y_precision: f64,
    pub(super) projection: ProjectionInfo,
}

impl MapHeader {
    fn parse(bytes: &[u8], name: &str) -> Result<MapHeader, String> {
        // gdal's TABMAPHeaderBlock::InitBlockFromData
        let invalid = |reason: &str| format!("{name} is not a valid .map file: {reason}");
        let header = bytes
            .get(..MINIMUM_BLOCK_SIZE)
            .ok_or_else(|| invalid("the header block is truncated"))?;
        let i16_at = |offset: usize| i16::from_le_bytes([header[offset], header[offset + 1]]);
        let i32_at = |offset: usize| {
            i32::from_le_bytes(header[offset..offset + 4].try_into().expect("four bytes"))
        };
        let f64_at = |offset: usize| {
            f64::from_le_bytes(header[offset..offset + 8].try_into().expect("eight bytes"))
        };
        if i32_at(0x100) != 42_424_242 {
            return Err(invalid("the magic number at offset 256 is wrong"));
        }
        let version = i16_at(0x104);
        // gdal's TABMAPFile::Open reads a 1024 byte header block from version 500 on
        let header_size = if version >= 500 {
            1024
        } else {
            MINIMUM_BLOCK_SIZE
        };
        if bytes.len() < header_size {
            return Err(invalid("the header block is truncated"));
        }
        let block_size = usize::try_from(i16_at(0x106))
            .ok()
            .filter(|&size| size >= MINIMUM_BLOCK_SIZE)
            .ok_or_else(|| invalid("the block size is below 512 bytes"))?;
        let coordinate_precision = header[0x160];
        let (mut x_scale, mut y_scale) = (f64_at(0x170), f64_at(0x178));
        if x_scale == 0.0 || y_scale == 0.0 {
            return Err(invalid("the coordinate scale is zero"));
        }
        let (mut x_displacement, mut y_displacement) = (f64_at(0x180), f64_at(0x188));
        // gdal's mitab derives the scale of a version 100 file from its coordinate precision
        if version <= 100 {
            x_scale = 10f64.powf(f64::from(coordinate_precision));
            y_scale = x_scale;
            x_displacement = 0.0;
            y_displacement = 0.0;
        }
        let mut projection_parameters = [0.0; 7];
        for (index, parameter) in projection_parameters.iter_mut().take(6).enumerate() {
            *parameter = f64_at(0x190 + 8 * index);
        }
        let projection_id = header[0x16d];
        if projection_id == 35 && version >= 500 {
            projection_parameters[6] =
                f64::from_le_bytes(bytes[0x268..0x270].try_into().expect("eight bytes"));
        }
        let mut datum_parameters = [0.0; 5];
        // gdal's mitab zeroes the datum parameters of version 200 files, which hold junk there
        if version > 200 {
            for (index, parameter) in datum_parameters.iter_mut().enumerate() {
                *parameter = f64_at(0x1d8 + 8 * index);
            }
        }
        // gdal's TABMAPHeaderBlock::UpdatePrecision rounds coordinates to the power of ten nearest the scale
        let precision = |scale: f64| 10f64.powf(scale.log10().round());
        Ok(MapHeader {
            bounds: [i32_at(0x110), i32_at(0x114), i32_at(0x118), i32_at(0x11c)],
            point_count: i32_at(0x13c),
            line_count: i32_at(0x140),
            region_count: i32_at(0x144),
            text_count: i32_at(0x148),
            quadrant: header[0x161],
            block_size,
            x_scale,
            y_scale,
            x_displacement,
            y_displacement,
            x_precision: precision(x_scale),
            y_precision: precision(y_scale),
            projection: ProjectionInfo {
                projection_id,
                ellipsoid_id: header[0x16e],
                units_id: header[0x16f],
                projection_parameters,
                // mapinfo writes the datum number only from version 500 on
                datum_id: if version >= 500 { i16_at(0x16a) } else { 0 },
                datum_shift: [f64_at(0x1c0), f64_at(0x1c8), f64_at(0x1d0)],
                datum_parameters,
            },
        })
    }

    pub(super) fn coordinate(&self, x: i32, y: i32) -> Coord {
        // gdal's TABMAPHeaderBlock::Int2Coordsys, where quadrant 0 of version 100 files is quadrant 3
        let flips_x = matches!(self.quadrant, 0 | 2 | 3);
        let flips_y = matches!(self.quadrant, 0 | 3 | 4);
        let mut coordinate_x = match flips_x {
            true => -(f64::from(x) + self.x_displacement) / self.x_scale,
            false => (f64::from(x) - self.x_displacement) / self.x_scale,
        };
        let mut coordinate_y = match flips_y {
            true => -(f64::from(y) + self.y_displacement) / self.y_scale,
            false => (f64::from(y) - self.y_displacement) / self.y_scale,
        };
        if self.x_precision > 0.0 && self.y_precision > 0.0 {
            coordinate_x = (coordinate_x * self.x_precision).round() / self.x_precision;
            coordinate_y = (coordinate_y * self.y_precision).round() / self.y_precision;
        }
        Coord::new(coordinate_x, coordinate_y)
    }

    pub(super) fn distance(&self, x: i32, y: i32) -> (f64, f64) {
        // gdal's TABMAPHeaderBlock::Int2CoordsysDist scales without displacing or rounding
        (f64::from(x) / self.x_scale, f64::from(y) / self.y_scale)
    }
}

pub(super) struct MapFile {
    bytes: Vec<u8>,
    name: String,
    ids: Vec<u8>,
    id_name: String,
    pub(super) header: MapHeader,
}

impl MapFile {
    pub(super) fn parse(
        bytes: Vec<u8>,
        name: String,
        ids: Vec<u8>,
        id_name: String,
    ) -> Result<MapFile, String> {
        let header = MapHeader::parse(&bytes, &name)?;
        Ok(MapFile {
            bytes,
            name,
            ids,
            id_name,
            header,
        })
    }

    pub(super) fn ogr_geometry_type(&self) -> &'static str {
        // gdal's TABFile::Open sets the layer type from the object counts in the .map header
        let header = &self.header;
        let mut points = header.point_count;
        if points >= 0 && header.text_count >= 0 && points < i32::MAX - header.text_count {
            points += header.text_count;
        }
        match (points, header.line_count, header.region_count) {
            (1.., 0, 0) => "Point",
            (0, 1.., 0) => "LineString",
            (0, 0, 0) => "None",
            _ => "Geometry",
        }
    }

    pub(super) fn object(
        &self,
        feature_id: i32,
    ) -> Result<Option<(ObjectType, BlockCursor<'_>)>, String> {
        // gdal's TABMAPFile::MoveToObjId, reading the object offset from the .id file
        let id_offset = (feature_id as usize - 1) * 4;
        let offset_bytes = self.ids.get(id_offset..id_offset + 4).ok_or_else(|| {
            format!(
                "{} has no object offset for feature {feature_id}",
                self.id_name
            )
        })?;
        let offset = i32::from_le_bytes(offset_bytes.try_into().expect("four bytes"));
        if offset == 0 {
            return Ok(None);
        }
        let (start, data_end) = self.block(offset, OBJECT_BLOCK, OBJECT_BLOCK_HEADER_SIZE)?;
        let mut cursor = BlockCursor {
            map: self,
            position: offset as usize,
            data_end,
            next_block: 0,
            origin: (self.i32_at(start + 4), self.i32_at(start + 8)),
        };
        let code = cursor.u8()?;
        let stored_id = cursor.i32()?;
        if stored_id == feature_id | 0x4000_0000 {
            return Err(format!(
                "{}: object {feature_id} is marked as deleted in the .map but not in the .id file",
                self.name
            ));
        }
        if stored_id != feature_id {
            return Err(format!(
                "{}: the object at offset {offset} has id {stored_id} where the .id file expects {feature_id}",
                self.name
            ));
        }
        Ok(object_type(code).map(|object_type| (object_type, cursor)))
    }

    fn block(
        &self,
        offset: i32,
        block_type: u8,
        header_size: usize,
    ) -> Result<(usize, usize), String> {
        // gdal's TABRawBinBlock::GotoByteInFile loads the whole block that holds the offset
        let block_size = self.header.block_size;
        let invalid =
            |reason: &str| format!("{}: the block holding offset {offset} {reason}", self.name);
        let offset = usize::try_from(offset).map_err(|_| invalid("is before the file start"))?;
        let start = offset / block_size * block_size;
        let block = self
            .bytes
            .get(start..start + block_size)
            .ok_or_else(|| invalid("runs past the end of the file"))?;
        if start == 0 || block[0] != block_type {
            return Err(invalid(&format!("is not a block of type {block_type}")));
        }
        let data_size = usize::try_from(i16::from_le_bytes([block[2], block[3]]))
            .ok()
            .filter(|&size| size + header_size <= block_size)
            .ok_or_else(|| invalid("has a data size that does not fit the block"))?;
        Ok((start, start + header_size + data_size))
    }

    fn i32_at(&self, offset: usize) -> i32 {
        i32::from_le_bytes(
            self.bytes[offset..offset + 4]
                .try_into()
                .expect("block headers lie inside loaded blocks"),
        )
    }

    pub(super) fn coordinate_cursor(
        &self,
        offset: i32,
        origin: (i32, i32),
    ) -> Result<BlockCursor<'_>, String> {
        // gdal's TABMAPFile::GetCoordBlock steps over the block header when the offset is a block start
        let mut cursor = BlockCursor {
            map: self,
            position: 0,
            data_end: 0,
            next_block: 0,
            origin,
        };
        let start = cursor.load_coordinate_block(offset)?;
        cursor.position = match offset as usize == start {
            true => start + COORDINATE_BLOCK_HEADER_SIZE,
            false => offset as usize,
        };
        Ok(cursor)
    }
}

pub(super) struct BlockCursor<'a> {
    map: &'a MapFile,
    position: usize,
    data_end: usize,
    next_block: i32,
    origin: (i32, i32),
}

impl BlockCursor<'_> {
    fn load_coordinate_block(&mut self, offset: i32) -> Result<usize, String> {
        let (start, data_end) =
            self.map
                .block(offset, COORDINATE_BLOCK, COORDINATE_BLOCK_HEADER_SIZE)?;
        self.data_end = data_end;
        self.next_block = self.map.i32_at(start + 4);
        Ok(start)
    }

    fn fill(&mut self, out: &mut [u8]) -> Result<(), String> {
        // gdal's TABMAPCoordBlock::ReadBytes carries a read on into the next block of the chain
        let mut filled = 0;
        while filled < out.len() {
            if self.position >= self.data_end && self.next_block > 0 {
                let start = self.load_coordinate_block(self.next_block)?;
                self.position = start + COORDINATE_BLOCK_HEADER_SIZE;
            }
            let wanted = out.len() - filled;
            let available = self.data_end.saturating_sub(self.position);
            let count = match (wanted > available, available > 0 && self.next_block > 0) {
                (false, _) => wanted,
                (true, true) => available,
                (true, false) => {
                    return Err(format!(
                        "{}: {wanted} bytes at offset {} run past the end of their block",
                        self.map.name, self.position
                    ));
                }
            };
            out[filled..filled + count]
                .copy_from_slice(&self.map.bytes[self.position..self.position + count]);
            filled += count;
            self.position += count;
        }
        Ok(())
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], String> {
        let mut out = [0; N];
        self.fill(&mut out)?;
        Ok(out)
    }

    pub(super) fn u8(&mut self) -> Result<u8, String> {
        Ok(self.array::<1>()?[0])
    }

    pub(super) fn i16(&mut self) -> Result<i16, String> {
        Ok(i16::from_le_bytes(self.array()?))
    }

    pub(super) fn i32(&mut self) -> Result<i32, String> {
        Ok(i32::from_le_bytes(self.array()?))
    }

    pub(super) fn skip(&mut self, count: usize) -> Result<(), String> {
        self.fill(&mut vec![0; count])
    }

    pub(super) fn point(&mut self, compressed: bool) -> Result<Coord, String> {
        // gdal's ReadIntCoord adds compressed 16 bit coordinates to the origin, saturating at the i32 limits
        let (x, y) = match compressed {
            true => (
                i32::from(self.i16()?).saturating_add(self.origin.0),
                i32::from(self.i16()?).saturating_add(self.origin.1),
            ),
            false => (self.i32()?, self.i32()?),
        };
        Ok(self.map.header.coordinate(x, y))
    }
}
