use std::fs::File;
use std::path::PathBuf;

use terrano_core::{CogReader, TypedBand};

use crate::bands::{PixelOffset, mosaicked, narrowed};
use crate::caps::Dtype;
use crate::elements::cog::{band_count, cog_dtype, read_window};
use crate::elements::rpc::in_file;
use crate::error::{Error, Result};

pub(crate) struct SceneTile {
    pub(crate) path: PathBuf,
    pub(crate) reader: CogReader<File>,
    pub(crate) column: usize,
    pub(crate) row: usize,
    pub(crate) columns: usize,
    pub(crate) rows: usize,
    pub(crate) first_band: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LevelSize {
    pub(crate) width: usize,
    pub(crate) height: usize,
}

pub(crate) struct SceneImage {
    tiles: Vec<SceneTile>,
    levels: Vec<LevelSize>,
    bands: u16,
}

impl SceneImage {
    pub(crate) fn single(path: PathBuf, reader: CogReader<File>) -> Result<SceneImage> {
        let bands = band_count(&reader)?;
        let levels = reader
            .levels()
            .iter()
            .map(|level| LevelSize {
                width: level.width,
                height: level.height,
            })
            .collect();
        let base = &reader.levels()[0];
        let (columns, rows) = (base.width, base.height);
        Ok(SceneImage {
            tiles: vec![SceneTile {
                path,
                reader,
                column: 0,
                row: 0,
                columns,
                rows,
                first_band: 0,
            }],
            levels,
            bands,
        })
    }

    pub(crate) fn mosaic(size: LevelSize, bands: u16, tiles: Vec<SceneTile>) -> Result<SceneImage> {
        let first = tiles
            .first()
            .ok_or_else(|| Error::Source("a mosaic needs at least one tile".to_string()))?;
        let format = first.reader.levels()[0].sample_format();
        for tile in &tiles {
            let base = &tile.reader.levels()[0];
            if base.sample_format() != format {
                return Err(in_file(
                    &tile.path,
                    format!(
                        "has {:?} samples, where {} has {format:?}",
                        base.sample_format(),
                        first.path.display()
                    ),
                ));
            }
            let tile_bands = usize::from(band_count(&tile.reader)?);
            if tile.first_band + tile_bands > usize::from(bands) {
                return Err(in_file(
                    &tile.path,
                    format!("has {tile_bands} bands, more than the image's {bands}"),
                ));
            }
        }
        let shared_overview = |level: usize| {
            let factor = 1 << level;
            tiles.iter().all(|tile| {
                let base = &tile.reader.levels()[0];
                tile.column % factor == 0
                    && tile.row % factor == 0
                    && tile.reader.levels().get(level).is_some_and(|overview| {
                        overview.width == base.width.div_ceil(factor)
                            && overview.height == base.height.div_ceil(factor)
                    })
            })
        };
        let level_count = tiles
            .iter()
            .map(|tile| tile.reader.levels().len())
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

    pub(crate) fn levels(&self) -> &[LevelSize] {
        &self.levels
    }

    pub(crate) fn bands(&self) -> u16 {
        self.bands
    }

    pub(crate) fn masked(&self) -> bool {
        self.tiles
            .iter()
            .any(|tile| tile.reader.levels()[0].masked())
    }

    pub(crate) fn dtype(&self, nodata: Option<f64>) -> Result<Dtype> {
        cog_dtype(&self.tiles[0].reader, nodata)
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
            return read_window(
                &tile.reader,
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
            let overview = &tile.reader.levels()[level];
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
            let bands = read_window(
                &tile.reader,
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
                true => Ok(narrowed(
                    dtype,
                    columns,
                    rows,
                    1.0,
                    vec![f64::NAN; columns * rows],
                )),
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
