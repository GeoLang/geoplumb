use smartcore::linalg::basic::arrays::Array;
use smartcore::linalg::basic::matrix::DenseMatrix;
use smartcore::linalg::traits::evd::EVDDecomposable;
use terrano_core::Raster;

use crate::bands::{RasterBands, narrowed_raster};
use crate::caps::{
    BandDtypes, BandKinds, CapsPattern, CapsSet, Constraint, Dtype, FieldMask, RasterPattern,
    SetField, ValueKind,
};
use crate::chunk::{Chunk, RasterChunk};
use crate::element::Transform;
use crate::elements::hydrology::check_region;
use crate::engine::Engine;
use crate::error::{Error, Result};
use crate::graph::NodeId;
use crate::window::{Bbox, WindowReq};
use crate::zonal::for_each_tile;

fn pca_error(message: impl std::fmt::Display) -> Error {
    Error::PrincipalComponents(message.to_string())
}

pub(crate) struct CovarianceSums {
    pub(crate) pixels: u64,
    // sums of differences from the first pixel keep digits that sums of squared values lose
    first_pixel: Vec<f64>,
    differences: Vec<f64>,
    products: Vec<f64>,
}

impl CovarianceSums {
    pub(crate) fn new(first_pixel: &[f64]) -> CovarianceSums {
        let bands = first_pixel.len();
        CovarianceSums {
            pixels: 0,
            first_pixel: first_pixel.to_vec(),
            differences: vec![0.0; bands],
            products: vec![0.0; bands * bands],
        }
    }

    pub(crate) fn add(&mut self, values: &[f64]) {
        self.pixels += 1;
        let bands = values.len();
        for (row, value) in values.iter().enumerate() {
            let difference = value - self.first_pixel[row];
            self.differences[row] += difference;
            for (column, other) in values.iter().enumerate() {
                self.products[row * bands + column] +=
                    difference * (other - self.first_pixel[column]);
            }
        }
    }

    pub(crate) fn means(&self) -> Vec<f64> {
        self.first_pixel
            .iter()
            .zip(&self.differences)
            .map(|(first, sum)| first + sum / self.pixels as f64)
            .collect()
    }

    pub(crate) fn covariance(&self) -> Result<DenseMatrix<f64>> {
        let bands = self.first_pixel.len();
        let pixels = self.pixels as f64;
        let covariance = self
            .products
            .iter()
            .enumerate()
            .map(|(index, product)| {
                let (row, column) = (index / bands, index % bands);
                (product - self.differences[row] * self.differences[column] / pixels)
                    / (pixels - 1.0)
            })
            .collect();
        DenseMatrix::new(bands, bands, covariance, false).map_err(pca_error)
    }
}

pub struct PrincipalComponentAnalysis {
    pub components: PrincipalComponents,
    pub eigenvalues: Vec<f64>,
    pub pixels: u64,
}

pub async fn principal_components(
    engine: &Engine,
    node: NodeId,
    region: Bbox,
    components: usize,
) -> Result<PrincipalComponentAnalysis> {
    check_region("pca", &region)?;
    let window = WindowReq {
        bbox: region,
        resolution: engine.grid(node).base_resolution,
        time: None,
    };
    let mut sums: Option<CovarianceSums> = None;
    for_each_tile(engine, node, &window, |tile| {
        let valid = tile.valid_pixels()?;
        for values in valid.values_by_pixel.chunks_exact(tile.bands.band_count()) {
            sums.get_or_insert_with(|| CovarianceSums::new(values))
                .add(values);
        }
        Ok(())
    })
    .await?;
    let sums = sums
        .filter(|sums| sums.pixels > 1)
        .ok_or_else(|| pca_error("the region has fewer than two pixels with every band"))?;
    let bands = sums.first_pixel.len();
    if components > bands {
        return Err(pca_error(format!(
            "{components} components out of {bands} bands"
        )));
    }
    let decomposition = sums.covariance()?.evd_mut(true).map_err(pca_error)?;
    let eigenvalues = decomposition.d;
    let rounding_error = eigenvalues[0] * bands as f64 * f64::EPSILON;
    let mut loadings = Vec::with_capacity(components);
    for (component, eigenvalue) in eigenvalues.iter().enumerate().take(components) {
        if *eigenvalue <= rounding_error {
            return Err(pca_error(format!(
                "component {} has no variance, the bands vary in {component} directions over the region",
                component + 1
            )));
        }
        let direction: Vec<f64> = (0..bands)
            .map(|band| *decomposition.V.get((band, component)))
            .collect();
        let largest = direction
            .iter()
            .copied()
            .max_by(|a, b| a.abs().total_cmp(&b.abs()))
            .expect("a raster has a band");
        let scale = largest.signum() / eigenvalue.sqrt();
        loadings.push(direction.iter().map(|loading| loading * scale).collect());
    }
    Ok(PrincipalComponentAnalysis {
        components: PrincipalComponents {
            means: sums.means(),
            loadings,
        },
        eigenvalues,
        pixels: sums.pixels,
    })
}

#[derive(serde::Serialize, serde::Deserialize)]
pub struct PrincipalComponents {
    means: Vec<f64>,
    loadings: Vec<Vec<f64>>,
}

impl Transform for PrincipalComponents {
    fn identity(&self) -> String {
        format!(
            "PrincipalComponents means={:?} loadings={:?}",
            self.means, self.loadings
        )
    }

    fn constraint(&self) -> Constraint {
        Constraint::Derived {
            input: CapsSet::one(CapsPattern::Raster(RasterPattern {
                bands: SetField::one(self.means.len() as u16),
                ..RasterPattern::default()
            })),
            passthrough: FieldMask {
                bands: false,
                dtypes: false,
                value_kinds: false,
                ..FieldMask::ALL
            },
            output: CapsPattern::Raster(RasterPattern {
                bands: SetField::one(self.loadings.len() as u16),
                dtypes: SetField::one(BandDtypes::from(Dtype::F32)),
                value_kinds: SetField::one(BandKinds::from(ValueKind::Continuous)),
                ..RasterPattern::default()
            }),
        }
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(*out)
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let input = input.raster()?.crop_to(&out.bbox);
        let (columns, rows) = (input.width(), input.height());
        let valid = input.valid_pixels()?;
        let component_band = |loadings: &Vec<f64>| {
            let mut component = vec![f64::NAN; columns * rows];
            let pixel_values = valid.values_by_pixel.chunks_exact(self.means.len());
            for (pixel, values) in valid.pixels.iter().zip(pixel_values) {
                component[*pixel] = values
                    .iter()
                    .zip(&self.means)
                    .zip(loadings)
                    .map(|((value, mean), loading)| (value - mean) * loading)
                    .sum();
            }
            let component = Raster::from_vec(columns, rows, component, input.resolution, f64::NAN)?;
            narrowed_raster(Dtype::F32, &component)
        };
        let bands = self
            .loadings
            .iter()
            .map(component_band)
            .collect::<Result<Vec<_>>>()?;
        Ok(Chunk::Raster(RasterChunk {
            bands: RasterBands::new(bands)?,
            bbox: input.bbox,
            resolution: input.resolution,
            crs: input.crs.clone(),
        }))
    }
}
