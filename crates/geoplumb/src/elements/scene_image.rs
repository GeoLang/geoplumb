use std::fs::File;
use std::path::{Path, PathBuf};

use terrano_core::{CogReader, Nodata, SampleFormat, TypedBand};

use crate::bands::{PixelOffset, absent_band, mosaicked};
use crate::caps::Dtype;
use crate::elements::cog::{
    band_count, cog_dtype, in_stored_row_order, open_local_tiff, read_window,
};
#[cfg(feature = "jp2")]
use crate::elements::jp2::Jp2Tile;
use crate::elements::rpc::in_file;
use crate::error::{Error, Result};

pub(crate) enum TileReader {
    GeoTiff(CogReader<File>),
    #[cfg(feature = "jp2")]
    Jp2(Jp2Tile),
}

impl TileReader {
    fn of_tiff(reader: CogReader<File>) -> TileReader {
        // RPCs give the row in the file
        TileReader::GeoTiff(in_stored_row_order(reader))
    }

    pub(crate) fn open(path: &Path) -> Result<TileReader> {
        let jpeg_2000 = path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| {
                extension.eq_ignore_ascii_case("jp2") || extension.eq_ignore_ascii_case("j2k")
            });
        match jpeg_2000 {
            #[cfg(feature = "jp2")]
            true => Ok(TileReader::Jp2(Jp2Tile::open(path)?)),
            #[cfg(not(feature = "jp2"))]
            true => Err(in_file(
                path,
                "is JPEG 2000, which needs a geoplumb built with --features jp2".to_string(),
            )),
            false => Ok(TileReader::of_tiff(open_local_tiff(path)?.0)),
        }
    }

    pub(crate) fn levels(&self) -> Vec<LevelSize> {
        match self {
            TileReader::GeoTiff(reader) => reader
                .levels()
                .iter()
                .map(|level| LevelSize {
                    width: level.width,
                    height: level.height,
                })
                .collect(),
            #[cfg(feature = "jp2")]
            TileReader::Jp2(tile) => tile
                .levels()
                .iter()
                .map(|level| LevelSize {
                    width: level.columns,
                    height: level.rows,
                })
                .collect(),
        }
    }

    pub(crate) fn bands(&self) -> usize {
        match self {
            TileReader::GeoTiff(reader) => reader.levels()[0].samples,
            #[cfg(feature = "jp2")]
            TileReader::Jp2(tile) => tile.bands(),
        }
    }

    fn sample_format(&self) -> SampleFormat {
        match self {
            TileReader::GeoTiff(reader) => reader.levels()[0].sample_format(),
            #[cfg(feature = "jp2")]
            TileReader::Jp2(tile) => tile.format(),
        }
    }

    fn masked(&self) -> bool {
        match self {
            TileReader::GeoTiff(reader) => reader.levels()[0].masked(),
            #[cfg(feature = "jp2")]
            TileReader::Jp2(_) => false,
        }
    }

    fn dtype(&self, nodata: Option<f64>) -> Result<Dtype> {
        match self {
            TileReader::GeoTiff(reader) => cog_dtype(reader, nodata),
            #[cfg(feature = "jp2")]
            TileReader::Jp2(tile) => Dtype::from_format(tile.format(), nodata),
        }
    }

    fn read_window(
        &self,
        level: usize,
        first: (usize, usize),
        size: (usize, usize),
        nodata: Option<f64>,
    ) -> Result<Vec<TypedBand>> {
        match self {
            TileReader::GeoTiff(reader) => {
                read_window(reader, level, first, size, nodata.map(Nodata::F64))
            }
            #[cfg(feature = "jp2")]
            TileReader::Jp2(tile) => tile.read_window(level, first, size, nodata),
        }
    }
}

pub struct SceneTile {
    pub path: PathBuf,
    pub(crate) reader: TileReader,
    pub column: usize,
    pub row: usize,
    pub columns: usize,
    pub rows: usize,
    pub first_band: usize,
}

impl SceneTile {
    pub fn bands(&self) -> usize {
        self.reader.bands()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LevelSize {
    pub width: usize,
    pub height: usize,
}

pub struct SceneImage {
    tiles: Vec<SceneTile>,
    levels: Vec<LevelSize>,
    bands: u16,
}

impl SceneImage {
    pub(crate) fn single(path: PathBuf, reader: CogReader<File>) -> Result<SceneImage> {
        let bands = band_count(&reader)?;
        let reader = TileReader::of_tiff(reader);
        let levels = reader.levels();
        let LevelSize { width, height } = levels[0];
        Ok(SceneImage {
            tiles: vec![SceneTile {
                path,
                reader,
                column: 0,
                row: 0,
                columns: width,
                rows: height,
                first_band: 0,
            }],
            levels,
            bands,
        })
    }

    pub(crate) fn one_file_per_band(files: Vec<(PathBuf, TileReader)>) -> Result<SceneImage> {
        let (first_path, first) = files
            .first()
            .ok_or_else(|| Error::Source("an image needs at least one file".to_string()))?;
        let first_levels = first.levels();
        let layout = |reader: &TileReader| {
            (
                reader.bands(),
                reader.sample_format(),
                reader.levels()[0].width,
                reader.levels()[0].height,
            )
        };
        for (path, reader) in &files {
            if reader.bands() != 1 || layout(reader) != layout(first) {
                return Err(in_file(
                    path,
                    format!(
                        "has (bands, samples, width, height) {:?}, and {} has {:?}, where each file is one band of an image",
                        layout(reader),
                        first_path.display(),
                        layout(first)
                    ),
                ));
            }
        }
        let bands = u16::try_from(files.len())
            .map_err(|_| in_file(first_path, format!("is one of {} files", files.len())))?;
        let levels = first_levels
            .iter()
            .enumerate()
            .take_while(|(index, level)| {
                files
                    .iter()
                    .all(|(_, reader)| reader.levels().get(*index) == Some(*level))
            })
            .map(|(_, level)| *level)
            .collect();
        let LevelSize { width, height } = first_levels[0];
        let tiles = files
            .into_iter()
            .enumerate()
            .map(|(first_band, (path, reader))| SceneTile {
                path,
                reader,
                column: 0,
                row: 0,
                columns: width,
                rows: height,
                first_band,
            })
            .collect();
        Ok(SceneImage {
            tiles,
            levels,
            bands,
        })
    }

    pub(crate) fn mosaic(size: LevelSize, bands: u16, tiles: Vec<SceneTile>) -> Result<SceneImage> {
        let first = tiles
            .first()
            .ok_or_else(|| Error::Source("a mosaic needs at least one tile".to_string()))?;
        let format = first.reader.sample_format();
        for tile in &tiles {
            if tile.reader.sample_format() != format {
                return Err(in_file(
                    &tile.path,
                    format!(
                        "has {:?} samples, where {} has {format:?}",
                        tile.reader.sample_format(),
                        first.path.display()
                    ),
                ));
            }
            let tile_bands = tile.reader.bands();
            if tile.first_band + tile_bands > usize::from(bands) {
                return Err(in_file(
                    &tile.path,
                    format!("has {tile_bands} bands, more than the image's {bands}"),
                ));
            }
        }
        let tile_levels: Vec<Vec<LevelSize>> =
            tiles.iter().map(|tile| tile.reader.levels()).collect();
        let shared_overview = |level: usize| {
            let factor = 1 << level;
            tiles.iter().zip(&tile_levels).all(|(tile, levels)| {
                let base = levels[0];
                tile.column % factor == 0
                    && tile.row % factor == 0
                    && levels.get(level).is_some_and(|overview| {
                        overview.width == base.width.div_ceil(factor)
                            && overview.height == base.height.div_ceil(factor)
                    })
            })
        };
        let level_count = tile_levels
            .iter()
            .map(Vec::len)
            .min()
            .expect("the mosaic has a first tile");
        let levels = (0..level_count)
            .take_while(|&level| level == 0 || shared_overview(level))
            .map(|level| LevelSize {
                width: size.width.div_ceil(1 << level),
                height: size.height.div_ceil(1 << level),
            })
            .collect();
        Ok(SceneImage {
            tiles,
            levels,
            bands,
        })
    }

    pub fn levels(&self) -> &[LevelSize] {
        &self.levels
    }

    pub fn bands(&self) -> u16 {
        self.bands
    }

    pub fn tiles(&self) -> &[SceneTile] {
        &self.tiles
    }

    pub fn sample_format(&self) -> SampleFormat {
        self.tiles[0].reader.sample_format()
    }

    pub(crate) fn masked(&self) -> bool {
        self.tiles.iter().any(|tile| tile.reader.masked())
    }

    pub(crate) fn dtype(&self, nodata: Option<f64>) -> Result<Dtype> {
        self.tiles[0].reader.dtype(nodata)
    }

    pub(crate) fn read_window(
        &self,
        level: usize,
        (first_column, first_row): (usize, usize),
        (columns, rows): (usize, usize),
        nodata: Option<f64>,
    ) -> Result<Vec<TypedBand>> {
        if let [tile] = self.tiles.as_slice()
            && tile.column == 0
            && tile.row == 0
        {
            return tile.reader.read_window(
                level,
                (first_column, first_row),
                (columns, rows),
                nodata,
            );
        }
        let factor = 1 << level;
        let mut placed: Vec<Vec<(TypedBand, PixelOffset)>> =
            (0..self.bands).map(|_| Vec::new()).collect();
        for tile in &self.tiles {
            let overview = tile.reader.levels()[level];
            let tile_column = tile.column / factor;
            let tile_row = tile.row / factor;
            let tile_columns = tile.columns.div_ceil(factor).min(overview.width);
            let tile_rows = tile.rows.div_ceil(factor).min(overview.height);
            let start_column = first_column.max(tile_column);
            let end_column = (first_column + columns).min(tile_column + tile_columns);
            let start_row = first_row.max(tile_row);
            let end_row = (first_row + rows).min(tile_row + tile_rows);
            if start_column >= end_column || start_row >= end_row {
                continue;
            }
            let bands = tile
                .reader
                .read_window(
                    level,
                    (start_column - tile_column, start_row - tile_row),
                    (end_column - start_column, end_row - start_row),
                    nodata,
                )
                .map_err(|e| in_file(&tile.path, e.to_string()))?;
            let offset = PixelOffset {
                col: (start_column - first_column) as isize,
                row: (start_row - first_row) as isize,
            };
            for (index, band) in bands.into_iter().enumerate() {
                placed[tile.first_band + index].push((band, offset));
            }
        }
        let dtype = self.dtype(nodata)?;
        placed
            .into_iter()
            .map(|sources| match sources.is_empty() {
                true => Ok(absent_band(dtype, columns, rows, 1.0)),
                false => {
                    let sources: Vec<(&TypedBand, PixelOffset)> = sources
                        .iter()
                        .map(|(band, offset)| (band, *offset))
                        .collect();
                    mosaicked(&sources, columns, rows, 1.0)
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn south_up_files_are_read_in_stored_row_order() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/rpc_fixture/rpc_scene.tif");
        let pixels = |row_step: f64| {
            let reader = open_local_tiff(&path).unwrap().0;
            let reader = reader.with_geotransform([0.0, 1.0, 0.0, 0.0, 0.0, row_step]);
            let image = SceneImage::single(path.clone(), reader).unwrap();
            let bands = image.read_window(0, (100, 200), (6, 4), None).unwrap();
            bands[0].to_raster().unwrap().data().to_vec()
        };
        let stored: Vec<f64> = (0..24)
            .map(|index| ((100 + index % 6) * 3 + (200 + index / 6) * 5) % 251)
            .map(f64::from)
            .collect();
        assert_eq!(pixels(1.0), stored);
        assert_eq!(pixels(-1.0), stored);
    }
}
