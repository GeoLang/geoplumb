use std::env;
use std::path::PathBuf;

use geoplumb_server::config::Config;
use geoplumb_server::{
    DEFAULT_CACHE_BYTES, DEFAULT_GPU_CACHE_BYTES, Layer, open_cuda_graphs, router,
};
use projicio_core::registry::grid_alternative_for_file;

const DEFAULT_PORT: u16 = 3000;

fn warn_without_proj_grids() {
    let folders = projicio_core::horizontal_shift_grid::proj_directories();
    let has_grid = folders
        .iter()
        .filter_map(|folder| folder.read_dir().ok())
        .flatten()
        .flatten()
        .any(|file| {
            file.file_name()
                .to_str()
                .is_some_and(|name| grid_alternative_for_file(name).is_some())
        });
    if has_grid {
        return;
    }
    let searched: Vec<String> = folders
        .iter()
        .map(|folder| folder.display().to_string())
        .collect();
    eprintln!(
        "geoplumb-server: warning: no PROJ grid file in {}. Datum shifts that need a grid run without it and are less accurate. A dem_crs with geoid heights and a PROJ string with a required +nadgrids file fail. See \"PROJ grids\" in docs/reference.md",
        searched.join(", ")
    );
}

#[tokio::main]
async fn main() {
    projicio_core::horizontal_shift_grid::search_proj_directories();
    warn_without_proj_grids();
    if let Err(message) = run().await {
        eprintln!("geoplumb-server: {message}");
        std::process::exit(1);
    }
}

async fn run() -> Result<(), String> {
    let path = env::var("GEOPLUMB_LAYERS")
        .map_err(|_| "set GEOPLUMB_LAYERS to a layer toml file".to_string())?;
    let text = std::fs::read_to_string(&path).map_err(|e| format!("{path}: {e}"))?;
    let config = Config::parse(&text).map_err(|e| format!("{path}: {e}"))?;
    let budget = env_number("GEOPLUMB_CACHE_BYTES", DEFAULT_CACHE_BYTES)?;
    let gpu_budget = env_number("GEOPLUMB_GPU_CACHE_BYTES", DEFAULT_GPU_CACHE_BYTES)?;
    let port = env_number("PORT", DEFAULT_PORT)?;
    let disk = env::var_os("GEOPLUMB_DISK_CACHE").map(PathBuf::from);
    let export_dir = env::var_os("GEOPLUMB_EXPORT_DIR").map(PathBuf::from);

    // opening sources is blocking: a stac layer searches its anchor bbox
    // and a cog layer reads a file header
    let layers = tokio::task::spawn_blocking(move || {
        let cuda_graphs = open_cuda_graphs(&config.layers, gpu_budget)?;
        Layer::build_all(config, budget, disk.as_deref(), cuda_graphs.as_ref())
    })
    .await
    .expect("layer build panicked")?;

    for refresh in layers.iter().filter_map(Layer::source_refresh) {
        tokio::spawn(refresh);
    }
    let bind = format!("0.0.0.0:{port}");
    let names: Vec<&str> = layers.iter().map(|l| l.info().name.as_str()).collect();
    println!(
        "geoplumb-server listening on {bind}, layers: {}",
        names.join(", ")
    );
    let listener = tokio::net::TcpListener::bind(&bind)
        .await
        .map_err(|e| format!("{bind}: {e}"))?;
    axum::serve(listener, router(layers, export_dir))
        .await
        .map_err(|e| e.to_string())
}

fn env_number<T: std::str::FromStr>(key: &str, default: T) -> Result<T, String> {
    match env::var(key) {
        Err(_) => Ok(default),
        Ok(value) => value
            .parse()
            .map_err(|_| format!("{key} is not a number: {value:?}")),
    }
}
