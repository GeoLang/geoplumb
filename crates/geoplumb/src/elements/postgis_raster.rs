use std::sync::Arc;

use futures::future::BoxFuture;
use terrano_core::{SampleFormat, TypedBand};

use super::postgis::{Database, quote_identifier, quoted_table};
use crate::bands::{RasterBands, saturated};
use crate::caps::{
    BandDtypes, BandKinds, CapsPattern, CapsSet, Constraint, Crs, Dtype, RasterPattern, ResRange,
    SetField,
};
use crate::chunk::{Chunk, RasterChunk};
use crate::element::Source;
use crate::elements::cog::LevelSampling;
use crate::elements::vrt::masked_by_nodata;
use crate::error::{Error, Result};
use crate::window::{Bbox, GridSpec, WindowReq};

#[derive(Debug, Clone, Copy, PartialEq)]
struct PixelType {
    code: u8,
    name: &'static str,
    format: SampleFormat,
}

// postgis's rt_pixtype codes, with the gdal data type PostGISRaster's TranslateDataType gives each
const PIXEL_TYPES: [PixelType; 11] = [
    PixelType {
        code: 0,
        name: "1BB",
        format: SampleFormat::U8,
    },
    PixelType {
        code: 1,
        name: "2BUI",
        format: SampleFormat::U8,
    },
    PixelType {
        code: 2,
        name: "4BUI",
        format: SampleFormat::U8,
    },
    PixelType {
        code: 3,
        name: "8BSI",
        format: SampleFormat::I8,
    },
    PixelType {
        code: 4,
        name: "8BUI",
        format: SampleFormat::U8,
    },
    PixelType {
        code: 5,
        name: "16BSI",
        format: SampleFormat::I16,
    },
    PixelType {
        code: 6,
        name: "16BUI",
        format: SampleFormat::U16,
    },
    PixelType {
        code: 7,
        name: "32BSI",
        format: SampleFormat::I32,
    },
    PixelType {
        code: 8,
        name: "32BUI",
        format: SampleFormat::U32,
    },
    PixelType {
        code: 10,
        name: "32BF",
        format: SampleFormat::F32,
    },
    PixelType {
        code: 11,
        name: "64BF",
        format: SampleFormat::F64,
    },
];

struct TileBand {
    pixel_type: PixelType,
    nodata: Option<f64>,
    values: Vec<f64>,
}

struct RasterTile {
    upper_left_x: f64,
    upper_left_y: f64,
    width: usize,
    height: usize,
    bands: Vec<TileBand>,
}

struct WkbCursor<'a> {
    bytes: &'a [u8],
    at: usize,
    little_endian: bool,
}

impl<'a> WkbCursor<'a> {
    fn take<const N: usize>(&mut self) -> std::result::Result<[u8; N], String> {
        let taken = self
            .bytes
            .get(self.at..self.at + N)
            .ok_or_else(|| format!("{} bytes end before byte {}", self.bytes.len(), self.at + N))?;
        self.at += N;
        let mut array: [u8; N] = taken.try_into().expect("the slice is N bytes");
        if !self.little_endian {
            array.reverse();
        }
        Ok(array)
    }

    fn byte(&mut self) -> std::result::Result<u8, String> {
        Ok(self.take::<1>()?[0])
    }

    fn u16(&mut self) -> std::result::Result<u16, String> {
        Ok(u16::from_le_bytes(self.take()?))
    }

    fn f64(&mut self) -> std::result::Result<f64, String> {
        Ok(f64::from_le_bytes(self.take()?))
    }

    fn sample(&mut self, format: SampleFormat) -> std::result::Result<f64, String> {
        Ok(match format {
            SampleFormat::U8 => f64::from(self.byte()?),
            SampleFormat::I8 => f64::from(i8::from_le_bytes(self.take()?)),
            SampleFormat::U16 => f64::from(self.u16()?),
            SampleFormat::I16 => f64::from(i16::from_le_bytes(self.take()?)),
            SampleFormat::U32 => f64::from(u32::from_le_bytes(self.take()?)),
            SampleFormat::I32 => f64::from(i32::from_le_bytes(self.take()?)),
            SampleFormat::F32 => f64::from(f32::from_le_bytes(self.take()?)),
            SampleFormat::F64 => self.f64()?,
            SampleFormat::I64
            | SampleFormat::U64
            | SampleFormat::CI16
            | SampleFormat::CI32
            | SampleFormat::CF32
            | SampleFormat::CF64 => {
                return Err(format!("postgis has no {} pixel type", format.name()));
            }
        })
    }
}

fn read_raster_wkb(bytes: &[u8]) -> std::result::Result<RasterTile, String> {
    // postgis's raster wkb is a header, then per band a flag byte, the nodata value and the pixels
    let mut cursor = WkbCursor {
        bytes,
        at: 0,
        little_endian: true,
    };
    cursor.little_endian = match cursor.byte()? {
        0 => false,
        1 => true,
        other => return Err(format!("byte order marker {other} is neither 0 nor 1")),
    };
    let version = cursor.u16()?;
    if version != 0 {
        return Err(format!(
            "raster wkb version {version}, geoplumb reads version 0"
        ));
    }
    let band_count = cursor.u16()?;
    let mut georeference = [0.0; 6];
    for number in &mut georeference {
        *number = cursor.f64()?;
    }
    let [
        _scale_x,
        _scale_y,
        upper_left_x,
        upper_left_y,
        _skew_x,
        _skew_y,
    ] = georeference;
    let _srid = cursor.take::<4>()?;
    let width = usize::from(cursor.u16()?);
    let height = usize::from(cursor.u16()?);
    let mut bands = Vec::with_capacity(usize::from(band_count));
    for band in 1..=band_count {
        let flags = cursor.byte()?;
        let code = flags & 0x0F;
        let pixel_type = PIXEL_TYPES
            .into_iter()
            .find(|pixel_type| pixel_type.code == code)
            .ok_or_else(|| {
                format!("band {band} has pixel type {code}, which gdal does not read")
            })?;
        // flag 0x80 marks an out-db band, which holds a file path in place of pixels
        if flags & 0x80 != 0 {
            return Err(format!(
                "band {band} is out-db, geoplumb reads rasters stored in the database"
            ));
        }
        let nodata = cursor.sample(pixel_type.format)?;
        // flag 0x40 marks a band with a nodata value, which the wkb carries either way
        let nodata = (flags & 0x40 != 0).then_some(nodata);
        let values = (0..width * height)
            .map(|_| cursor.sample(pixel_type.format))
            .collect::<std::result::Result<Vec<f64>, String>>()?;
        bands.push(TileBand {
            pixel_type,
            nodata,
            values,
        });
    }
    Ok(RasterTile {
        upper_left_x,
        upper_left_y,
        width,
        height,
        bands,
    })
}

struct BandLayout {
    pixel_type: PixelType,
    nodata: Option<f64>,
    dtype: Dtype,
}

struct TileTable {
    database: Database,
    table: String,
    window_query: String,
    bands: Vec<BandLayout>,
    columns: usize,
    rows: usize,
    origin_x: f64,
    origin_y: f64,
    pixel_size: f64,
}

impl TileTable {
    fn in_table(&self, message: String) -> Error {
        self.database
            .error(format!("table {}: {message}", self.table))
    }

    fn place(
        &self,
        tile: &RasterTile,
        (column, row): (usize, usize),
        (columns, rows): (usize, usize),
        values: &mut [Vec<f64>],
    ) -> Result<()> {
        let same_layout = tile.bands.len() == self.bands.len()
            && tile
                .bands
                .iter()
                .zip(&self.bands)
                .all(|(tile_band, band)| tile_band.pixel_type == band.pixel_type);
        if !same_layout {
            let types = |names: Vec<&str>| names.join(", ");
            return Err(self.in_table(format!(
                "a tile has bands {}, the first tile {}",
                types(tile.bands.iter().map(|band| band.pixel_type.name).collect()),
                types(self.bands.iter().map(|band| band.pixel_type.name).collect()),
            )));
        }
        // gdal's GetDstWin places a tile at its upper left corner rounded to the nearest pixel
        let tile_column =
            (0.5 + (tile.upper_left_x - self.origin_x) / self.pixel_size).floor() as i64;
        let tile_row = (0.5 + (self.origin_y - tile.upper_left_y) / self.pixel_size).floor() as i64;
        let window_column = tile_column - column as i64;
        let window_row = tile_row - row as i64;
        for (tile_band, (band, values)) in tile.bands.iter().zip(self.bands.iter().zip(values)) {
            let format = band.pixel_type.format;
            for tile_y in 0..tile.height {
                let Ok(y) = usize::try_from(window_row + tile_y as i64) else {
                    continue;
                };
                if y >= rows {
                    break;
                }
                for tile_x in 0..tile.width {
                    let Ok(x) = usize::try_from(window_column + tile_x as i64) else {
                        continue;
                    };
                    if x >= columns {
                        break;
                    }
                    let value = tile_band.values[tile_y * tile.width + tile_x];
                    // gdal adds each tile as a complex source with the band's nodata
                    let masked = band.nodata.is_some_and(|nodata| {
                        masked_by_nodata(value, nodata, format, format, false)
                    });
                    if !masked {
                        values[y * columns + x] = value;
                    }
                }
            }
        }
        Ok(())
    }

    fn window(
        &self,
        (column, row): (usize, usize),
        (columns, rows): (usize, usize),
    ) -> Result<Vec<TypedBand>> {
        // gdal fills a band with its nodata value, or zero without one, before the tiles
        let mut values: Vec<Vec<f64>> = self
            .bands
            .iter()
            .map(|band| vec![band.nodata.unwrap_or(0.0); columns * rows])
            .collect();
        if columns > 0 && rows > 0 {
            // pixel centres, so tiles that only touch the window's edge are not fetched
            let west = self.origin_x + (column as f64 + 0.5) * self.pixel_size;
            let east = self.origin_x + ((column + columns) as f64 - 0.5) * self.pixel_size;
            let north = self.origin_y - (row as f64 + 0.5) * self.pixel_size;
            let south = self.origin_y - ((row + rows) as f64 - 0.5) * self.pixel_size;
            let tiles = self
                .database
                .query(&self.window_query, &[&west, &south, &east, &north])?;
            for tile in &tiles {
                let wkb: &[u8] = tile.try_get(0).map_err(|e| self.in_table(e.to_string()))?;
                let tile = read_raster_wkb(wkb).map_err(|e| self.in_table(e))?;
                self.place(&tile, (column, row), (columns, rows), &mut values)?;
            }
        }
        self.bands
            .iter()
            .zip(values)
            .map(|(band, mut values)| {
                // geoplumb marks absent float cells with nan
                if let (true, Some(nodata)) = (band.pixel_type.format.is_float(), band.nodata) {
                    for value in values.iter_mut().filter(|value| **value == nodata) {
                        *value = f64::NAN;
                    }
                }
                saturated(band.dtype, columns, rows, self.pixel_size, values)
            })
            .collect()
    }
}

pub struct PostgisRasterSrc {
    tiles: Arc<TileTable>,
    crs: Crs,
    value_kinds: BandKinds,
}

impl PostgisRasterSrc {
    pub fn open(
        connection: &str,
        table: &str,
        column: Option<&str>,
        value_kinds: impl Into<BandKinds>,
    ) -> Result<PostgisRasterSrc> {
        let database = Database::open(connection)?;
        let in_table = |message: String| database.error(format!("table {table}: {message}"));
        let from = quoted_table(table);
        let columns = database.columns(&from)?;
        let raster_column = match column {
            Some(name) => {
                let found = columns
                    .iter()
                    .find(|column| column.name == name)
                    .ok_or_else(|| in_table(format!("has no column {name}")))?;
                if found.type_name != "raster" {
                    return Err(in_table(format!(
                        "column {name} is a {}, not a raster",
                        found.type_name
                    )));
                }
                name.to_string()
            }
            None => {
                let raster_columns: Vec<&str> = columns
                    .iter()
                    .filter(|column| column.type_name == "raster")
                    .map(|column| column.name.as_str())
                    .collect();
                match raster_columns[..] {
                    [only] => only.to_string(),
                    [] => return Err(in_table("has no raster column".into())),
                    _ => {
                        return Err(in_table(format!(
                            "has raster columns {}, name one in column",
                            raster_columns.join(", ")
                        )));
                    }
                }
            }
        };
        let raster = quote_identifier(&raster_column);

        let summary = database.query(
            &format!(
                "SELECT count(DISTINCT ST_SRID({raster})), min(ST_SRID({raster})), \
                 min(ST_ScaleX({raster})), max(ST_ScaleX({raster})), \
                 min(ST_ScaleY({raster})), max(ST_ScaleY({raster})), \
                 max(abs(ST_SkewX({raster}))), max(abs(ST_SkewY({raster}))), \
                 min(ST_UpperLeftX({raster})), max(ST_UpperLeftY({raster})), \
                 max(ST_UpperLeftX({raster}) + ST_Width({raster}) * ST_ScaleX({raster})), \
                 min(ST_UpperLeftY({raster}) + ST_Height({raster}) * ST_ScaleY({raster})) \
                 FROM {from}"
            ),
            &[],
        )?;
        let summary = &summary[0];
        let srids: i64 = summary.get(0);
        if srids > 1 {
            return Err(in_table(format!(
                "column {raster_column} mixes {srids} srids, as gdal refuses too"
            )));
        }
        let srid: Option<i32> = summary.get(1);
        let numbers: [Option<f64>; 10] = std::array::from_fn(|index| summary.get(index + 2));
        let (
            Some(srid),
            [
                Some(min_scale_x),
                Some(max_scale_x),
                Some(min_scale_y),
                Some(max_scale_y),
                Some(skew_x),
                Some(skew_y),
                Some(west),
                Some(north),
                Some(east),
                Some(south),
            ],
        ) = (srid, numbers)
        else {
            return Err(in_table(format!("column {raster_column} holds no tile")));
        };
        if min_scale_x != max_scale_x || min_scale_y != max_scale_y {
            return Err(in_table(format!(
                "tiles have pixels {min_scale_x} to {max_scale_x} wide and {min_scale_y} to \
                 {max_scale_y} high, geoplumb reads tiles of one pixel size"
            )));
        }
        if skew_x != 0.0 || skew_y != 0.0 {
            return Err(in_table(
                "tiles are skewed, geoplumb reads north-up tiles".into(),
            ));
        }
        if min_scale_x <= 0.0 || -min_scale_y != min_scale_x {
            return Err(in_table(format!(
                "pixels are {min_scale_x} by {min_scale_y}, geoplumb reads square north-up pixels"
            )));
        }
        let pixel_size = min_scale_x;
        let crs = database
            .srid_crs(srid)
            .map_err(|e| in_table(format!("srid {srid}: {e}")))?;

        let first = database.query(
            &format!("SELECT ST_AsBinary({raster}) FROM {from} WHERE {raster} IS NOT NULL LIMIT 1"),
            &[],
        )?;
        let [first] = &first[..] else {
            return Err(in_table(format!("column {raster_column} holds no tile")));
        };
        let first = read_raster_wkb(first.get(0)).map_err(in_table)?;
        // gdal's GetBandsMetadata takes every band's type and nodata from one tile
        let bands = first
            .bands
            .iter()
            .map(|band| {
                Ok(BandLayout {
                    pixel_type: band.pixel_type,
                    nodata: band.nodata,
                    dtype: Dtype::from_format(band.pixel_type.format, band.nodata)?,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let value_kinds = value_kinds.into();
        if !value_kinds.fits(bands.len()) {
            return Err(in_table(format!(
                "{value_kinds:?} does not fit tiles of {} bands",
                bands.len()
            )));
        }
        let window_query = format!(
            "SELECT ST_AsBinary({raster}) FROM {from} \
             WHERE {raster} && ST_MakeEnvelope($1, $2, $3, $4, {srid})"
        );
        Ok(PostgisRasterSrc {
            tiles: Arc::new(TileTable {
                database,
                table: table.to_string(),
                window_query,
                bands,
                // gdal's ConstructOneDatasetFromTiles sizes the raster by rint of the extent over the pixel
                columns: ((east - west) / pixel_size).round_ties_even() as usize,
                rows: ((north - south) / pixel_size).round_ties_even() as usize,
                origin_x: west,
                origin_y: north,
                pixel_size,
            }),
            crs,
            value_kinds,
        })
    }
}

fn read_chunk(
    tiles: &TileTable,
    req: &WindowReq,
    value_kinds: &BandKinds,
    crs: Crs,
) -> Result<RasterChunk> {
    let sampling = LevelSampling::new(
        req,
        (tiles.origin_x, tiles.origin_y),
        (tiles.pixel_size, tiles.pixel_size),
        (tiles.columns, tiles.rows),
    );
    let window = tiles.window(
        (sampling.columns.read_start, sampling.rows.read_start),
        (sampling.columns.read_len, sampling.rows.read_len),
    )?;
    let bands = window
        .iter()
        .enumerate()
        .map(|(index, band)| sampling.output_band(band, value_kinds.band(index)))
        .collect::<Result<_>>()?;
    Ok(RasterChunk {
        bands: RasterBands::new(bands)?,
        bbox: req.bbox,
        resolution: req.resolution,
        crs,
    })
}

impl Source for PostgisRasterSrc {
    fn identity(&self) -> String {
        let tiles = &self.tiles;
        format!(
            "PostgisRasterSrc connection={:?} query={:?} value_kinds={:?}",
            tiles.database.connection, tiles.window_query, self.value_kinds
        )
    }

    fn identity_names_data_version(&self) -> bool {
        false
    }

    fn constraint(&self) -> Constraint {
        let dtypes = self.tiles.bands.iter().map(|band| band.dtype).collect();
        Constraint::Produces(CapsSet::one(CapsPattern::Raster(RasterPattern {
            dtypes: SetField::one(BandDtypes::from_bands(dtypes)),
            bands: SetField::one(self.tiles.bands.len() as u16),
            crs: SetField::one(self.crs.clone()),
            resolution: ResRange::at_least(self.tiles.pixel_size),
            chunk_px: SetField::Any,
            value_kinds: SetField::one(self.value_kinds.clone()),
            masked: SetField::one(false),
        })))
    }

    fn grid(&self) -> GridSpec {
        GridSpec {
            origin_x: self.tiles.origin_x,
            origin_y: self.tiles.origin_y,
            base_resolution: self.tiles.pixel_size,
            chunk_px: 256,
            chunk_px_halving_levels: 0,
        }
    }

    fn extent(&self) -> Option<Bbox> {
        let tiles = &self.tiles;
        Some(Bbox::new(
            tiles.origin_x,
            tiles.origin_y - tiles.rows as f64 * tiles.pixel_size,
            tiles.origin_x + tiles.columns as f64 * tiles.pixel_size,
            tiles.origin_y,
        ))
    }

    fn read<'a>(&'a self, req: &'a WindowReq) -> BoxFuture<'a, Result<Chunk>> {
        let tiles = Arc::clone(&self.tiles);
        let req = *req;
        let value_kinds = self.value_kinds.clone();
        let crs = self.crs.clone();
        Box::pin(async move {
            crate::engine::offload(move || {
                read_chunk(&tiles, &req, &value_kinds, crs).map(Chunk::Raster)
            })
            .await
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tile_wkb(little_endian: bool, flags: u8, nodata: i16, values: &[i16]) -> Vec<u8> {
        let mut bytes = vec![u8::from(little_endian)];
        let mut push = |field: &[u8]| {
            let mut field = field.to_vec();
            if !little_endian {
                field.reverse();
            }
            bytes.extend(field);
        };
        push(&0u16.to_le_bytes());
        push(&1u16.to_le_bytes());
        for number in [0.5, -0.5, 10.0, 20.0, 0.0, 0.0] {
            push(&f64::to_le_bytes(number));
        }
        push(&4326i32.to_le_bytes());
        push(&2u16.to_le_bytes());
        push(&2u16.to_le_bytes());
        push(&[flags]);
        push(&nodata.to_le_bytes());
        for value in values {
            push(&value.to_le_bytes());
        }
        bytes
    }

    #[test]
    fn raster_wkb_reads_in_either_byte_order() {
        for little_endian in [true, false] {
            let tile = read_raster_wkb(&tile_wkb(
                little_endian,
                0x40 | 5,
                -9999,
                &[1, -2, 300, -9999],
            ))
            .unwrap();
            assert_eq!((tile.upper_left_x, tile.upper_left_y), (10.0, 20.0));
            assert_eq!((tile.width, tile.height), (2, 2));
            let band = &tile.bands[0];
            assert_eq!(band.pixel_type.name, "16BSI");
            assert_eq!(band.nodata, Some(-9999.0));
            assert_eq!(band.values, vec![1.0, -2.0, 300.0, -9999.0]);
        }
    }

    #[test]
    fn a_band_without_the_nodata_flag_has_no_nodata() {
        let tile = read_raster_wkb(&tile_wkb(true, 5, 0, &[1, 2, 3, 4])).unwrap();
        assert_eq!(tile.bands[0].nodata, None);
    }

    #[test]
    fn an_out_db_band_is_refused() {
        let error = read_raster_wkb(&tile_wkb(true, 0x80 | 5, 0, &[1, 2, 3, 4]))
            .err()
            .expect("an out-db band is refused");
        assert!(error.contains("out-db"), "{error}");
    }
}
