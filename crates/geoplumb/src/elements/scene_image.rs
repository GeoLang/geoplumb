use std::path::Path;

use terrano_core::{CogReader, Nodata, RangeRead, SampleFormat, TypedBand};

use crate::bands::{PixelOffset, absent_band, mosaicked};
use crate::caps::Dtype;
use crate::elements::cog::{
    cog_dtype, image_file_version, in_stored_row_order, open_local_tiff, read_window,
};
use crate::elements::jp2::Jp2Tile;
use crate::elements::remote::RemoteRange;
use crate::error::{Error, Result};

trait PixelReader: Send + Sync {
    fn levels(&self) -> Vec<LevelSize>;

    fn bands(&self) -> usize;

    fn sample_format(&self) -> SampleFormat;

    fn masked(&self) -> bool;

    fn dtype(&self, nodata: Option<f64>) -> Result<Dtype>;

    fn block(&self) -> LevelSize;

    fn read_window(
        &self,
        level: usize,
        first: (usize, usize),
        size: (usize, usize),
        nodata: Option<f64>,
    ) -> Result<Vec<TypedBand>>;
}

impl<R: RangeRead + Send + Sync> PixelReader for CogReader<R> {
    fn levels(&self) -> Vec<LevelSize> {
        CogReader::levels(self)
            .iter()
            .map(|level| LevelSize {
                width: level.width,
                height: level.height,
            })
            .collect()
    }

    fn bands(&self) -> usize {
        CogReader::levels(self)[0].samples
    }

    fn sample_format(&self) -> SampleFormat {
        CogReader::levels(self)[0].sample_format()
    }

    fn masked(&self) -> bool {
        CogReader::levels(self)[0].masked()
    }

    fn dtype(&self, nodata: Option<f64>) -> Result<Dtype> {
        cog_dtype(self, nodata)
    }

    fn block(&self) -> LevelSize {
        let base = &CogReader::levels(self)[0];
        LevelSize {
            width: base.tile_width,
            height: base.tile_height,
        }
    }

    fn read_window(
        &self,
        level: usize,
        first: (usize, usize),
        size: (usize, usize),
        nodata: Option<f64>,
    ) -> Result<Vec<TypedBand>> {
        read_window(self, level, first, size, nodata.map(Nodata::F64))
    }
}

impl PixelReader for Jp2Tile {
    fn levels(&self) -> Vec<LevelSize> {
        Jp2Tile::levels(self)
            .iter()
            .map(|level| LevelSize {
                width: level.columns,
                height: level.rows,
            })
            .collect()
    }

    fn bands(&self) -> usize {
        Jp2Tile::bands(self)
    }

    fn sample_format(&self) -> SampleFormat {
        self.format()
    }

    fn masked(&self) -> bool {
        false
    }

    fn dtype(&self, nodata: Option<f64>) -> Result<Dtype> {
        Dtype::from_format(self.format(), nodata)
    }

    fn block(&self) -> LevelSize {
        // excalibur decodes only the code-blocks of a window
        LevelSize {
            width: 64,
            height: 64,
        }
    }

    fn read_window(
        &self,
        level: usize,
        first: (usize, usize),
        size: (usize, usize),
        nodata: Option<f64>,
    ) -> Result<Vec<TypedBand>> {
        Jp2Tile::read_window(self, level, first, size, nodata)
    }
}

pub(crate) struct ImageFile {
    location: String,
    version: String,
    pixels: Box<dyn PixelReader>,
}

impl ImageFile {
    pub(crate) fn open(path: &Path) -> Result<ImageFile> {
        let jpeg_2000 = path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| {
                extension.eq_ignore_ascii_case("jp2") || extension.eq_ignore_ascii_case("j2k")
            });
        if !jpeg_2000 {
            return Ok(ImageFile::of_local_tiff(path, open_local_tiff(path)?.0));
        }
        Ok(ImageFile {
            location: path.display().to_string(),
            version: image_file_version(path),
            pixels: Box::new(Jp2Tile::open(path)?),
        })
    }

    pub(crate) fn of_local_tiff(
        path: &Path,
        reader: CogReader<impl RangeRead + Send + Sync + 'static>,
    ) -> ImageFile {
        ImageFile {
            location: path.display().to_string(),
            version: image_file_version(path),
            // sensor models give the row in the file
            pixels: Box::new(in_stored_row_order(reader)),
        }
    }

    pub(crate) fn open_url(url: &str, range: RemoteRange) -> Result<ImageFile> {
        let range = range.at_current_version()?;
        let version = range.url_and_pinned_version();
        let reader = CogReader::open(range).map_err(|e| Error::Source(format!("{url}: {e}")))?;
        Ok(ImageFile {
            location: url.to_string(),
            version,
            pixels: Box::new(in_stored_row_order(reader)),
        })
    }

    pub(crate) fn levels(&self) -> Vec<LevelSize> {
        self.pixels.levels()
    }

    pub(crate) fn bands(&self) -> usize {
        self.pixels.bands()
    }

    pub(crate) fn error(&self, message: String) -> Error {
        Error::Source(format!("{}: {message}", self.location))
    }

    fn band_count(&self) -> Result<u16> {
        let bands = self.bands();
        u16::try_from(bands).map_err(|_| self.error(format!("has {bands} bands")))
    }
}

pub struct SceneTile {
    pub(crate) file: ImageFile,
    pub column: usize,
    pub row: usize,
    pub columns: usize,
    pub rows: usize,
    pub first_band: usize,
}

impl SceneTile {
    pub fn location(&self) -> &str {
        &self.file.location
    }

    pub fn bands(&self) -> usize {
        self.file.bands()
    }

    pub(crate) fn version(&self) -> &str {
        &self.file.version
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
    pub(crate) fn single(file: ImageFile) -> Result<SceneImage> {
        let bands = file.band_count()?;
        let levels = file.levels();
        let LevelSize { width, height } = levels[0];
        Ok(SceneImage {
            tiles: vec![SceneTile {
                file,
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

    pub(crate) fn one_file_per_band(files: Vec<ImageFile>) -> Result<SceneImage> {
        let first = files
            .first()
            .ok_or_else(|| Error::Source("an image needs at least one file".to_string()))?;
        let first_levels = first.levels();
        let layout = |file: &ImageFile| {
            let base = file.levels()[0];
            (
                file.bands(),
                file.pixels.sample_format(),
                base.width,
                base.height,
            )
        };
        for file in &files {
            if file.bands() != 1 || layout(file) != layout(first) {
                return Err(file.error(format!(
                    "has (bands, samples, width, height) {:?}, and {} has {:?}, where each file is one band of an image",
                    layout(file),
                    first.location,
                    layout(first)
                )));
            }
        }
        let bands = u16::try_from(files.len())
            .map_err(|_| first.error(format!("is one of {} files", files.len())))?;
        let levels = first_levels
            .iter()
            .enumerate()
            .take_while(|(index, level)| {
                files
                    .iter()
                    .all(|file| file.levels().get(*index) == Some(*level))
            })
            .map(|(_, level)| *level)
            .collect();
        let LevelSize { width, height } = first_levels[0];
        let tiles = files
            .into_iter()
            .enumerate()
            .map(|(first_band, file)| SceneTile {
                file,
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
        let format = first.file.pixels.sample_format();
        for tile in &tiles {
            let tile_format = tile.file.pixels.sample_format();
            if tile_format != format {
                return Err(tile.file.error(format!(
                    "has {tile_format:?} samples, where {} has {format:?}",
                    first.location()
                )));
            }
            let tile_bands = tile.bands();
            if tile.first_band + tile_bands > usize::from(bands) {
                return Err(tile.file.error(format!(
                    "has {tile_bands} bands, more than the image's {bands}"
                )));
            }
        }
        let tile_levels: Vec<Vec<LevelSize>> =
            tiles.iter().map(|tile| tile.file.levels()).collect();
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
        self.tiles[0].file.pixels.sample_format()
    }

    // the most pixels of one file that are decoded together
    pub fn largest_block(&self) -> LevelSize {
        self.tiles
            .iter()
            .map(|tile| tile.file.pixels.block())
            .max_by_key(|block| block.width * block.height)
            .expect("an image has a tile")
    }

    pub(crate) fn masked(&self) -> bool {
        self.tiles.iter().any(|tile| tile.file.pixels.masked())
    }

    pub(crate) fn dtype(&self, nodata: Option<f64>) -> Result<Dtype> {
        self.tiles[0].file.pixels.dtype(nodata)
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
            return tile.file.pixels.read_window(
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
            let overview = tile.file.levels()[level];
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
                .file
                .pixels
                .read_window(
                    level,
                    (start_column - tile_column, start_row - tile_row),
                    (end_column - start_column, end_row - start_row),
                    nodata,
                )
                .map_err(|e| tile.file.error(e.to_string()))?;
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
            let image = SceneImage::single(ImageFile::of_local_tiff(&path, reader)).unwrap();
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
