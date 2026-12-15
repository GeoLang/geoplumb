use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::ops::Range;
use std::sync::Mutex;

use super::{Tiles, segmentation_error};
use crate::error::Result;

pub(super) struct PartFile {
    file: Mutex<File>,
    pub(super) tiles: Tiles,
}

impl PartFile {
    pub(super) fn new(file: File, tiles: Tiles) -> PartFile {
        PartFile {
            file: Mutex::new(file),
            tiles,
        }
    }

    fn tile_start(&self, tile: usize) -> SeekFrom {
        let tile_bytes = self.tiles.tile_pixels.pow(2) * size_of::<u32>();
        SeekFrom::Start((tile * tile_bytes) as u64)
    }

    pub(super) fn write(&self, tile: usize, numbers: &[u32], parts_before: u32) -> Result<()> {
        let bytes: Vec<u8> = numbers
            .iter()
            .map(|&number| match number {
                0 => 0,
                part => part + parts_before,
            })
            .flat_map(u32::to_le_bytes)
            .collect();
        let mut file = self.file.lock().unwrap();
        file.seek(self.tile_start(tile))
            .and_then(|_| file.write_all(&bytes))
            .map_err(segmentation_error)
    }

    pub(super) fn read(&self, tile: usize) -> Result<Vec<u32>> {
        let window = self.tiles.window(tile);
        let mut bytes = vec![0; window.width * window.height * size_of::<u32>()];
        let mut file = self.file.lock().unwrap();
        file.seek(self.tile_start(tile))
            .and_then(|_| file.read_exact(&mut bytes))
            .map_err(segmentation_error)?;
        let (numbers, _) = bytes.as_chunks();
        Ok(numbers
            .iter()
            .map(|bytes| u32::from_le_bytes(*bytes))
            .collect())
    }

    pub(super) fn read_window(
        &self,
        rows: &Range<usize>,
        columns: &Range<usize>,
    ) -> Result<Vec<u32>> {
        let side = self.tiles.tile_pixels;
        let mut numbers = vec![0; rows.len() * columns.len()];
        for tile_row in rows.start / side..rows.end.div_ceil(side) {
            for tile_column in columns.start / side..columns.end.div_ceil(side) {
                let tile = tile_row * self.tiles.columns() + tile_column;
                let window = self.tiles.window(tile);
                let stored = self.read(tile)?;
                let first_column = columns.start.max(window.column);
                let end_column = columns.end.min(window.column + window.width);
                for row in rows.start.max(window.row)..rows.end.min(window.row + window.height) {
                    let from = (row - window.row) * window.width + first_column - window.column;
                    let to = (row - rows.start) * columns.len() + first_column - columns.start;
                    let width = end_column - first_column;
                    numbers[to..to + width].copy_from_slice(&stored[from..from + width]);
                }
            }
        }
        Ok(numbers)
    }
}
