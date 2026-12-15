use crate::bands::{RasterBands, narrowed};
use crate::caps::{
    BandDtypes, BandKinds, Caps, CapsPattern, Constraint, Dtype, FieldMask, RasterPattern,
    SetField, ValueKind,
};
use crate::chunk::{Chunk, RasterChunk};
use crate::element::Transform;
use crate::elements::terrain::single_band;
use crate::error::{Error, Result};
use crate::window::{Bbox, DirtyArea, WindowReq};
use terrano_core::Raster;

const FEATURE_COUNT: usize = 8;

// f64 sums of count * log2(count) gather rounding as the window slides, and the tile edges then differ
const LOGARITHM_UNITS: f64 = (1u64 << 32) as f64;

pub struct Texture {
    minimum: f64,
    maximum: f64,
    bins: usize,
    radius: u32,
    offset: [i32; 2],
    count_logarithms: Vec<i64>,
    input_extent: Option<Bbox>,
}

impl Texture {
    pub fn new(
        minimum: f64,
        maximum: f64,
        bins: u16,
        radius: u32,
        offset: [i32; 2],
    ) -> Result<Texture> {
        if minimum.is_nan() || maximum.is_nan() || maximum <= minimum {
            return Err(Error::InvalidGraph(format!(
                "texture needs a max above its min, got min {minimum} and max {maximum}"
            )));
        }
        if !(2..=256).contains(&bins) {
            return Err(Error::InvalidGraph(format!(
                "texture takes 2 to 256 bins, got {bins}"
            )));
        }
        let window_side = 2 * radius as usize + 1;
        let most_pairs = 2 * window_side * window_side;
        let count_logarithms = (0..=most_pairs)
            .map(|count| {
                let count = count as f64;
                (count * count.max(1.0).log2() * LOGARITHM_UNITS).round() as i64
            })
            .collect();
        Ok(Texture {
            minimum,
            maximum,
            bins: usize::from(bins),
            radius,
            offset,
            count_logarithms,
            input_extent: None,
        })
    }

    fn halo(&self, resolution: f64) -> f64 {
        let [columns, rows] = self.offset;
        let offset = columns.unsigned_abs().max(rows.unsigned_abs());
        (f64::from(self.radius) + f64::from(offset)) * resolution
    }

    fn cell_bins(&self, input: &RasterChunk, band: &Raster) -> Vec<Option<u16>> {
        let inside = |index: usize| {
            let column = (index % band.width()) as f64 + 0.5;
            let row = (index / band.width()) as f64 + 0.5;
            self.input_extent.is_none_or(|extent| {
                let x = input.bbox.min_x + column * input.resolution;
                let y = input.bbox.max_y - row * input.resolution;
                (extent.min_x..extent.max_x).contains(&x)
                    && (extent.min_y..extent.max_y).contains(&y)
            })
        };
        // otb's HaralickTextureExtraction clamps to min and max and divides min to max + 1 into bins
        let bins_per_unit_range = self.bins as f64 / (self.maximum + 1.0 - self.minimum);
        band.data()
            .iter()
            .enumerate()
            .map(|(index, &value)| {
                // integer bands with no nodata value are 0 outside the raster
                if value.is_nan() || !inside(index) {
                    return None;
                }
                let clamped = value.clamp(self.minimum, self.maximum);
                Some(((clamped - self.minimum) * bins_per_unit_range) as u16)
            })
            .collect()
    }

    fn pairs(&self, bins: &[Option<u16>], width: usize) -> Vec<Option<(u16, u16)>> {
        let height = bins.len() / width;
        let [column_offset, row_offset] = self.offset.map(|offset| offset as isize);
        (0..bins.len())
            .map(|index| {
                let column = (index % width).checked_add_signed(column_offset)?;
                let row = (index / width).checked_add_signed(row_offset)?;
                if column >= width || row >= height {
                    return None;
                }
                Some((bins[index]?, bins[row * width + column]?))
            })
            .collect()
    }

    fn features(&self, bins: &[Option<u16>], width: usize) -> Vec<Vec<f64>> {
        let height = bins.len() / width;
        let radius = self.radius as usize;
        let pairs = self.pairs(bins, width);
        let mut features = vec![vec![f64::NAN; width * height]; FEATURE_COUNT];
        let mut window = Cooccurrence::new(self.bins, &self.count_logarithms);
        for row in 0..height {
            window.clear();
            let window_rows = row.saturating_sub(radius)..(row + radius + 1).min(height);
            for entering in 0..width + radius {
                if let Some(leaving) = entering.checked_sub(2 * radius + 1) {
                    for window_row in window_rows.clone() {
                        window.change(pairs[window_row * width + leaving], -1);
                    }
                }
                if entering < width {
                    for window_row in window_rows.clone() {
                        window.change(pairs[window_row * width + entering], 1);
                    }
                }
                let Some(column) = entering.checked_sub(radius) else {
                    continue;
                };
                let cell = row * width + column;
                if bins[cell].is_none() || window.total == 0 {
                    continue;
                }
                for (feature, value) in features.iter_mut().zip(window.features()) {
                    feature[cell] = value;
                }
            }
        }
        features
    }
}

fn weighted_sum(counts: &[i32], weight: impl Fn(f64) -> f64) -> f64 {
    counts
        .iter()
        .enumerate()
        .map(|(bin, &count)| weight(bin as f64) * f64::from(count))
        .sum()
}

struct Cooccurrence<'a> {
    bins: usize,
    count_logarithms: &'a [i64],
    counts: Vec<i32>,
    marginals: Vec<i32>,
    sums: Vec<i32>,
    differences: Vec<i32>,
    total: i32,
    squares: i64,
    logarithms: i64,
}

impl Cooccurrence<'_> {
    fn new(bins: usize, count_logarithms: &[i64]) -> Cooccurrence<'_> {
        Cooccurrence {
            bins,
            count_logarithms,
            counts: vec![0; bins * bins],
            marginals: vec![0; bins],
            sums: vec![0; 2 * bins - 1],
            differences: vec![0; bins],
            total: 0,
            squares: 0,
            logarithms: 0,
        }
    }

    fn clear(&mut self) {
        self.counts.fill(0);
        self.marginals.fill(0);
        self.sums.fill(0);
        self.differences.fill(0);
        self.total = 0;
        self.squares = 0;
        self.logarithms = 0;
    }

    fn change(&mut self, pair: Option<(u16, u16)>, change: i32) {
        let Some((first, second)) = pair else {
            return;
        };
        let (first, second) = (usize::from(first), usize::from(second));
        for (row, column) in [(first, second), (second, first)] {
            let count = &mut self.counts[row * self.bins + column];
            let before = *count;
            *count += change;
            self.squares += i64::from(*count).pow(2) - i64::from(before).pow(2);
            self.logarithms +=
                self.count_logarithms[*count as usize] - self.count_logarithms[before as usize];
            self.marginals[row] += change;
        }
        self.sums[first + second] += 2 * change;
        self.differences[first.abs_diff(second)] += 2 * change;
        self.total += 2 * change;
    }

    fn features(&self) -> [f64; FEATURE_COUNT] {
        let total = f64::from(self.total);
        let mean = weighted_sum(&self.marginals, |bin| bin) / total;
        let variance = weighted_sum(&self.marginals, |bin| (bin - mean).powi(2)) / total;
        let sum_moment =
            |power: i32| weighted_sum(&self.sums, |sum| (sum - 2.0 * mean).powi(power)) / total;
        let inertia = weighted_sum(&self.differences, |difference| difference.powi(2)) / total;
        // covariance is a quarter of the variance of first + second less the variance of first - second
        let covariance = (sum_moment(2) - inertia) / 4.0;
        let marginal_mean = 1.0 / self.bins as f64;
        let marginal_variance = self
            .marginals
            .iter()
            .map(|&count| (f64::from(count) / total - marginal_mean).powi(2))
            .sum::<f64>()
            / self.bins as f64;
        // otb's ScalarImageToTexturesFilter divides by the squared variance, or by one below this tolerance
        let squared_variance = match variance * variance {
            small if small < 1e-4 => 1.0,
            squared => squared,
        };
        let haralick_correlation = match marginal_variance > 1e-8 {
            true => (covariance + mean * mean - marginal_mean * marginal_mean) / marginal_variance,
            false => 0.0,
        };
        [
            self.squares as f64 / (total * total),
            total.log2() - self.logarithms as f64 / LOGARITHM_UNITS / total,
            covariance / squared_variance,
            weighted_sum(&self.differences, |difference| {
                1.0 / (1.0 + difference.powi(2))
            }) / total,
            inertia,
            sum_moment(3),
            sum_moment(4),
            haralick_correlation,
        ]
    }
}

impl Transform for Texture {
    fn identity(&self) -> String {
        format!(
            "Texture min={:?} max={:?} bins={} radius={} offset={:?}",
            self.minimum, self.maximum, self.bins, self.radius, self.offset
        )
    }

    fn constraint(&self) -> Constraint {
        Constraint::Derived {
            input: single_band(),
            passthrough: FieldMask {
                bands: false,
                value_kinds: false,
                dtypes: false,
                masked: false,
                ..FieldMask::ALL
            },
            output: CapsPattern::Raster(RasterPattern {
                bands: SetField::one(FEATURE_COUNT as u16),
                value_kinds: SetField::one(BandKinds::from(ValueKind::Continuous)),
                dtypes: SetField::one(BandDtypes::from(Dtype::F32)),
                ..RasterPattern::default()
            }),
        }
    }

    fn configure(
        &mut self,
        _input: &Caps,
        input_extent: Option<Bbox>,
        _output: &Caps,
    ) -> Result<()> {
        self.input_extent = input_extent;
        Ok(())
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(out.with_window(out.bbox.expand(self.halo(out.resolution)), out.resolution))
    }

    fn spread(&self, dirty: &Bbox, resolution: f64) -> DirtyArea {
        DirtyArea::Bbox(dirty.expand(self.halo(resolution)))
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let input = input.raster()?;
        let band = input
            .bands
            .band(0)
            .ok_or(Error::Source("empty input chunk".into()))?
            .to_raster();
        let bands = self
            .features(&self.cell_bins(input, &band), band.width())
            .into_iter()
            .map(|values| {
                narrowed(
                    Dtype::F32,
                    band.width(),
                    band.height(),
                    input.resolution,
                    values,
                )
            })
            .collect();
        let full = RasterChunk {
            bands: RasterBands::new(bands)?,
            bbox: input.bbox,
            resolution: input.resolution,
            crs: input.crs.clone(),
        };
        Ok(Chunk::Raster(full.crop_to(&out.bbox)))
    }
}
