use std::path::PathBuf;

use clap::{Parser, Subcommand};
use geoplumb_server::ExportQuery;
use geoplumb_server::chips::{ChipLayersQuery, ChipsQuery, Sampling, write_chips};
use geoplumb_server::cli::{PyramidQuery, write_layer, write_pyramid};
use geoplumb_server::info::file_info;

#[derive(Parser)]
#[command(
    name = "geoplumb",
    about = "Write a geoplumb layer to disk, or print what a COG or a vector file declares"
)]
struct Arguments {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    #[command(
        about = "Write one layer of a layer TOML over a window: a raster layer as a COG, a vector layer as GeoJSON or a GeoPackage"
    )]
    Run {
        #[arg(help = "the layer TOML geoplumb-server reads")]
        layers: PathBuf,
        #[arg(help = "the name of the layer to write")]
        layer: String,
        // clap parses a value starting with a hyphen, like a western bbox, as a flag
        #[arg(
            long,
            allow_hyphen_values = true,
            help = "minx,miny,maxx,maxy in the units of --crs"
        )]
        bbox: String,
        #[arg(
            long,
            help = "the output crs: EPSG:<code>, WKT, PROJJSON or a PROJ string"
        )]
        crs: String,
        #[arg(long, help = "pixel size in the units of --crs")]
        resolution: f64,
        #[arg(
            long,
            help = "rfc 3339 start/end interval, the source's own when absent"
        )]
        t: Option<String>,
        #[arg(
            short = 'o',
            long = "output",
            help = "a .tif, .geojson or .gpkg path, an existing .gpkg keeps its other layers"
        )]
        output: PathBuf,
    },
    #[command(
        about = "Write the xyz tiles of one layer over a lon/lat bbox as <output>/z/x/y.png, or .mvt for a vector layer, as geoplumb-server serves them"
    )]
    Pyramid {
        #[arg(help = "the layer TOML geoplumb-server reads")]
        layers: PathBuf,
        #[arg(help = "the name of the layer to write")]
        layer: String,
        #[arg(
            long,
            allow_hyphen_values = true,
            help = "west,south,east,north in degrees"
        )]
        bbox: String,
        #[arg(long, default_value_t = 0, help = "the first zoom written")]
        min_zoom: u8,
        #[arg(long, help = "the last zoom written")]
        max_zoom: u8,
        #[arg(
            long,
            help = "rfc 3339 start/end interval, the source's own when absent"
        )]
        t: Option<String>,
        #[arg(
            short = 'o',
            long = "output",
            help = "the directory the tiles go under"
        )]
        output: PathBuf,
    },
    #[command(
        about = "Write training chips of an image layer and a label layer as COGs under <output>/train and <output>/validation, with chips.jsonl and stats.json"
    )]
    Chips {
        #[arg(help = "the layer TOML geoplumb-server reads")]
        layers: PathBuf,
        #[arg(long, help = "the layer the image chips come from")]
        image: String,
        #[arg(
            long,
            help = "the layer the label chips come from, one categorical integer band"
        )]
        label: String,
        #[arg(
            long,
            allow_hyphen_values = true,
            help = "minx,miny,maxx,maxy in the units of --crs"
        )]
        bbox: String,
        #[arg(
            long,
            help = "the chip crs: EPSG:<code>, WKT, PROJJSON or a PROJ string"
        )]
        crs: String,
        #[arg(long, help = "pixel size in the units of --crs")]
        resolution: f64,
        #[arg(
            long,
            help = "rfc 3339 start/end interval, the source's own when absent"
        )]
        t: Option<String>,
        #[arg(long, help = "chip side in pixels")]
        size: usize,
        #[arg(
            long,
            help = "the number of chips taken at random, every chip of the window when absent"
        )]
        count: Option<usize>,
        #[arg(
            long,
            requires = "count",
            help = "take each chip for the class with the fewest pixels in the chips so far"
        )]
        balanced: bool,
        #[arg(long, help = "seed of the random choices")]
        seed: u64,
        #[arg(long, help = "fraction of blocks that go to validation")]
        validation: f64,
        #[arg(long, help = "side of a split block in chips")]
        block: usize,
        #[arg(short = 'o', long = "output", help = "an empty or new directory")]
        output: PathBuf,
    },
    #[command(
        about = "Print the size, bands, sample format, CRS, geotransform, compression, nodata and overviews of a COG, or the layers, geometry type, feature count, extent, CRS and field types of a vector file"
    )]
    Info {
        #[arg(help = "a COG terrano reads, or a .geojson, .gpkg, .shp or .csv")]
        file: PathBuf,
        #[arg(long, requires = "y", help = "the x column of a csv")]
        x: Option<String>,
        #[arg(long, requires = "x", help = "the y column of a csv")]
        y: Option<String>,
    },
}

#[tokio::main]
async fn main() {
    let result = match Arguments::parse().command {
        Command::Run {
            layers,
            layer,
            bbox,
            crs,
            resolution,
            t,
            output,
        } => {
            let query = ExportQuery {
                bbox,
                crs,
                resolution,
                t,
            };
            write_layer(&layers, &layer, query, &output).await
        }
        Command::Pyramid {
            layers,
            layer,
            bbox,
            min_zoom,
            max_zoom,
            t,
            output,
        } => {
            let query = PyramidQuery {
                bbox,
                min_zoom,
                max_zoom,
                t,
            };
            write_pyramid(&layers, &layer, query, &output)
                .await
                .map(|written| println!("{written} tiles under {}", output.display()))
        }
        Command::Chips {
            layers,
            image,
            label,
            bbox,
            crs,
            resolution,
            t,
            size,
            count,
            balanced,
            seed,
            validation,
            block,
            output,
        } => {
            let query = ChipsQuery {
                layers: ChipLayersQuery {
                    image,
                    label,
                    window: ExportQuery {
                        bbox,
                        crs,
                        resolution,
                        t,
                    },
                    size,
                },
                sampling: match (count, balanced) {
                    (Some(count), true) => Sampling::Balanced { count },
                    (Some(count), false) => Sampling::Random { count },
                    (None, _) => Sampling::Grid,
                },
                seed,
                validation,
                block,
            };
            write_chips(&layers, query, &output).await.map(|written| {
                println!(
                    "{} training and {} validation chips under {}",
                    written.train,
                    written.validation,
                    output.display()
                )
            })
        }
        Command::Info { file, x, y } => {
            file_info(&file, x.as_deref().zip(y.as_deref())).map(|text| print!("{text}"))
        }
    };
    if let Err(message) = result {
        eprintln!("geoplumb: {message}");
        std::process::exit(1);
    }
}
