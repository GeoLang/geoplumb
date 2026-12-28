use std::error::Error;
use std::path::{Path, PathBuf};
use std::time::Instant;

use futures::executor::block_on;
use geoplumb::caps::ValueKind;
use geoplumb::element::{Source, Transform};
use geoplumb::elements::VrtSrc;
use geoplumb::elements::sensor_heights::{DemInterpolation, DemOptions};
use geoplumb::elements::sensor_ortho::{SceneGrid, SceneProduct, SensorOrtho, SensorSceneOptions};
use geoplumb::elements::sentinel1::{
    Backscatter, Polarisation, ProductLocation, Sentinel1Bands, Sentinel1Scene,
};
use geoplumb::resample::Kernel;
use geoplumb::window::WindowReq;
use geoplumb::{Bbox, Crs};

const TILE_PIXELS: f64 = 256.0;
const RUNS: usize = 21;

fn median_milliseconds(mut run: impl FnMut()) -> f64 {
    let mut times: Vec<f64> = (0..RUNS)
        .map(|_| {
            let start = Instant::now();
            run();
            start.elapsed().as_secs_f64() * 1000.0
        })
        .collect();
    times.sort_by(f64::total_cmp);
    times[RUNS / 2]
}

fn main() -> Result<(), Box<dyn Error>> {
    projicio_core::horizontal_shift_grid::search_proj_directories();
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let [product, dem, dem_crs, crs, x, y] = arguments.as_slice() else {
        return Err(
            "usage: sentinel1_tile_bench <product.SAFE> <dem.vrt> <dem crs> <output crs> <x> <y>"
                .into(),
        );
    };
    let (x, y): (f64, f64) = (x.parse()?, y.parse()?);
    let dem = VrtSrc::open(Path::new(dem), ValueKind::Continuous)?;
    let scene = SensorSceneOptions {
        product: SceneProduct::Sentinel1(Sentinel1Scene {
            location: ProductLocation::Directory(PathBuf::from(product)),
            bands: Sentinel1Bands {
                polarisations: vec![Polarisation::Vv],
                backscatter: Backscatter::Gamma0,
                remove_noise: true,
            },
            orbit: None,
        }),
        value_kinds: ValueKind::Continuous.into(),
        nodata: None,
        continuous_kernel: Kernel::Bilinear,
        toa_reflectance: false,
        crs: Crs::parse(crs)?,
        grid: SceneGrid::Suggested,
    };
    let options = DemOptions {
        interpolation: DemInterpolation::Bilinear,
        missing_value: Some(0.0),
        height: 0.0,
        height_scale: 1.0,
    };
    let start = Instant::now();
    let ortho = SensorOrtho::open(scene, &dem, &Crs::parse_projicio(dem_crs)?, options)?;
    println!("open {:.0} ms", start.elapsed().as_secs_f64() * 1000.0);
    let (grid, _) = ortho.output_grid(&dem.grid(), Source::extent(&dem))?;
    for level in [0, 2, 4] {
        let resolution = grid.resolution_at(level);
        let size = TILE_PIXELS * resolution;
        let request = WindowReq {
            bbox: Bbox::new(x, y - size, x + size, y),
            resolution,
            time: None,
        };
        let planned = ortho.plan(&request)?;
        let heights = block_on(dem.read(&planned))?;
        let read = median_milliseconds(|| {
            block_on(dem.read(&planned)).expect("the dem read once");
        });
        let compute = median_milliseconds(|| {
            ortho
                .compute(&request, &heights)
                .expect("the tile computed once");
        });
        println!("{resolution:.1} m pixels: dem read {read:.1} ms, compute {compute:.1} ms");
    }
    Ok(())
}
