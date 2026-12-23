use std::path::PathBuf;

use clap::{Parser, Subcommand};
use geoplumb::elements::{Geodatabase, write_filegdb_geopackage};
use geoplumb_server::ExportQuery;
use geoplumb_server::accuracy::{AccuracyQuery, accuracy_report};
use geoplumb_server::build_vrt::{BuildVrtQuery, ResolutionStrategy, build_vrt};
use geoplumb_server::chips::{ChipLayersQuery, ChipsQuery, Sampling, write_chips};
use geoplumb_server::cli::{
    PyramidPart, PyramidQuery, RunQuery, Shard, TiffArguments, write_layer, write_pyramid,
};
use geoplumb_server::info::file_info;
use geoplumb_server::pixel_info::{PointCoordinates, pixel_values};
use geoplumb_server::segment::{SegmentLabels, SegmentQuery, write_segments};
use geoplumb_server::tile_index::write_tile_index;
use geoplumb_server::translate::TranslateQuery;

#[derive(Parser)]
#[command(
    name = "geoplumb",
    about = "Write a geoplumb layer to disk, measure its accuracy, or print what a GeoTIFF or a vector file declares"
)]
struct Arguments {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    #[command(
        about = "Write one layer of a layer TOML: a raster layer as a COG, a plain GeoTIFF, NetCDF, Zarr, JPEG 2000, PNG, JPEG or WebP, a vector layer as GeoJSON, a GeoPackage, a shapefile, FlatGeobuf, GeoParquet, KML or a PostGIS table. With --crs and --resolution the output grid is the bbox at that pixel size, without them it is the raster layer's own grid, cut by --bbox or --srcwin as gdal_translate does"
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
            help = "minx,miny,maxx,maxy in the units of --crs, or of the layer's crs without --crs, then widened to whole layer pixels as gdal_translate -projwin does"
        )]
        bbox: Option<String>,
        #[arg(
            long,
            requires_all = ["bbox", "resolution"],
            help = "the output crs: EPSG:<code>, WKT, PROJJSON or a PROJ string"
        )]
        crs: Option<String>,
        #[arg(long, requires = "crs", help = "pixel size in the units of --crs")]
        resolution: Option<f64>,
        #[arg(
            long,
            allow_hyphen_values = true,
            conflicts_with_all = ["bbox", "crs"],
            help = "xoff,yoff,xsize,ysize in whole pixels of the layer's own grid, as gdal_translate -srcwin"
        )]
        srcwin: Option<String>,
        #[arg(
            long,
            conflicts_with = "crs",
            help = "width,height of the output, each pixels, a percent of the window like 50% or 0 to keep the aspect, as gdal_translate -outsize"
        )]
        outsize: Option<String>,
        #[arg(
            long,
            value_delimiter = ',',
            help = "the bands written, counted from 1, as gdal_translate -b"
        )]
        bands: Option<Vec<usize>>,
        #[arg(
            long,
            help = "the output sample type, one of u8, i8, u16, i16, u32, i32, f32, f64, as gdal_translate -ot"
        )]
        dtype: Option<String>,
        #[arg(
            long,
            num_args = 0..=1,
            require_equals = true,
            default_missing_value = "",
            allow_hyphen_values = true,
            help = "rescale values linearly as gdal_translate -scale: --scale alone, --scale=src_min,src_max or --scale=src_min,src_max,dst_min,dst_max"
        )]
        scale: Option<String>,
        #[arg(
            long,
            allow_hyphen_values = true,
            help = "the nodata value the output declares, or none, as gdal_translate -a_nodata"
        )]
        nodata: Option<String>,
        #[arg(
            long,
            help = "rfc 3339 start/end interval, the source's own when absent"
        )]
        t: Option<String>,
        #[command(flatten)]
        tiff: TiffArguments,
        #[arg(
            long,
            help = "gdalwarp's -r onto the output grid of a raster layer: near, bilinear, cubic, cubicspline, lanczos, average, mode, min, max or med. Each band is resampled by its value kind when absent"
        )]
        resampling: Option<String>,
        #[arg(
            short = 'o',
            long = "output",
            help = "a .tif, .nc, .zarr, .jp2, .png, .jpg, .webp, .geojson, .gpkg, .shp, .fgb, .parquet or .kml path, an existing .gpkg keeps its other layers, or PG:<connection string> for a new PostGIS table named after the layer"
        )]
        output: PathBuf,
        #[arg(
            long,
            help = "write a .geojson output as RFC 7946 sets it, in EPSG:4326 with no crs member and counterclockwise exterior rings, as ogr2ogr -lco RFC7946=YES"
        )]
        rfc7946: bool,
    },
    #[command(
        about = "Write the xyz tiles of one layer over a lon/lat bbox as <output>/z/x/y.png, or .mvt for a vector layer, or as one .mbtiles or .pmtiles file, the top zoom as geoplumb-server serves it and each png zoom below built from the one above as gdal2tiles builds it"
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
            long,
            value_name = "I/N",
            default_value = "0/1",
            help = "write one of n disjoint parts of the tiles, the parts counted from 0, so 0/4 to 3/4 together write them all. A raster layer needs --min-zoom equal to --max-zoom, and --overviews-only after the last part"
        )]
        shard: Shard,
        #[arg(
            long,
            conflicts_with = "shard",
            help = "build the png zooms below --max-zoom from the --max-zoom tiles already under the output directory"
        )]
        overviews_only: bool,
        #[arg(
            short = 'o',
            long = "output",
            help = "the directory the tiles go under, or a .mbtiles or .pmtiles path"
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
        about = "Print the confusion matrix of a classified layer against validation points or polygons, with the precision, recall and F-score of each class, kappa and the overall accuracy, as Orfeo ToolBox's ComputeConfusionMatrix"
    )]
    Accuracy {
        #[arg(help = "the layer TOML geoplumb-server reads")]
        layers: PathBuf,
        #[arg(help = "the classified layer, one categorical integer band")]
        layer: String,
        #[arg(
            long,
            help = "the layer of validation points or polygons, a geojson, gpkg, shapefile or csv source with no ops"
        )]
        reference: String,
        #[arg(
            long,
            help = "the integer property of the validation features with their class code"
        )]
        property: String,
        #[arg(
            long,
            help = "rfc 3339 start/end interval, the source's own when absent"
        )]
        t: Option<String>,
    },
    #[command(
        about = "Cut a raster layer into segments of similar neighbouring pixels, those of Orfeo ToolBox's LargeScaleMeanShift, and write them as polygons with the pixel count and the mean and variance of each band, or as a COG of segment numbers. With --labels each segment gets a class, and the COG has the classes"
    )]
    Segment {
        #[arg(help = "the layer TOML geoplumb-server reads")]
        layers: PathBuf,
        #[arg(help = "the layer to segment, a raster of continuous bands")]
        layer: String,
        #[arg(
            long,
            default_value_t = 5,
            help = "how far in pixels a mean is taken around a pixel, OTB's spatialr"
        )]
        radius: u32,
        #[arg(
            long,
            default_value_t = 15.0,
            help = "how far apart in the units of the bands two pixels can be to share a mean, OTB's ranger"
        )]
        range: f64,
        #[arg(
            long,
            default_value_t = 50,
            help = "segments with fewer pixels are merged into the neighbour with the closest mean, OTB's minsize"
        )]
        min_size: u32,
        #[arg(
            long,
            requires = "property",
            help = "a layer of points or polygons with classes to train on, a geojson, gpkg, shapefile or csv source with no ops"
        )]
        labels: Option<String>,
        #[arg(
            long,
            requires = "labels",
            help = "the integer property of the label features with their class code"
        )]
        property: Option<String>,
        #[arg(
            long,
            help = "rfc 3339 start/end interval, the source's own when absent"
        )]
        t: Option<String>,
        #[arg(
            short = 'o',
            long = "output",
            help = "a .tif, .geojson, .gpkg, .shp, .fgb, .parquet or .kml path, or PG:<connection string>"
        )]
        output: PathBuf,
    },
    #[command(
        about = "Print the size, bands, sample format, CRS, geotransform, compression, nodata and overviews of a COG, the same without compression and overviews for an AAIGrid, XYZ, ENVI, HFA, SRTMHGT or EHdr raster, the size, CRS, geotransform and bands of a VRT, or the layers, geometry type, feature count, extent, CRS and field types of a vector file or a PostGIS database"
    )]
    Info {
        #[arg(
            help = "a COG terrano reads, an AAIGrid, .xyz, ENVI data file, HFA .img, SRTM .hgt or EHdr data file, a .vrt, or a .geojson, .gpkg, .parquet, .shp, .gdb, .fgb, .kml, .kmz, .osm.pbf or .csv, or PG:<connection string>"
        )]
        file: PathBuf,
        #[arg(long, requires = "y", help = "the x column of a csv")]
        x: Option<String>,
        #[arg(long, requires = "x", help = "the y column of a csv")]
        y: Option<String>,
    },
    #[command(
        about = "Print the value of each band of a GeoTIFF at one point, one line per band, as gdallocationinfo -valonly"
    )]
    PixelInfo {
        #[arg(help = "a GeoTIFF terrano reads")]
        file: PathBuf,
        #[arg(
            allow_hyphen_values = true,
            help = "the pixel, or x in --crs or the file's crs"
        )]
        x: f64,
        #[arg(
            allow_hyphen_values = true,
            help = "the line, or y in --crs or the file's crs"
        )]
        y: f64,
        #[arg(
            long,
            conflicts_with = "crs",
            help = "x and y are in the file's crs, as gdallocationinfo -geoloc"
        )]
        geoloc: bool,
        #[arg(
            long,
            help = "the crs of x and y: EPSG:<code>, WKT, PROJJSON or a PROJ string, as gdallocationinfo -l_srs"
        )]
        crs: Option<String>,
        #[arg(
            long,
            value_delimiter = ',',
            help = "the bands printed, counted from 1, every band when absent"
        )]
        bands: Option<Vec<usize>>,
    },
    #[command(
        about = "Copy every layer of an Esri file geodatabase into a GeoPackage as ogr2ogr -f GPKG does, keeping object ids, Z, M, curves and multipatches, and print each layer's feature count"
    )]
    Convert {
        #[arg(help = "a .gdb directory")]
        input: PathBuf,
        #[arg(
            short = 'o',
            long = "output",
            help = "a .gpkg path, an existing .gpkg keeps its other layers"
        )]
        output: PathBuf,
    },
    #[command(
        about = "Write one polygon per GeoTIFF, its footprint, with the file path in a location field, as gdaltindex"
    )]
    TileIndex {
        #[arg(short = 'o', long = "output", help = "a .gpkg or .geojson path")]
        output: PathBuf,
        #[arg(required = true, help = "GeoTIFFs terrano reads, all in one crs")]
        files: Vec<PathBuf>,
    },
    #[command(
        about = "Write a VRT that mosaics GeoTIFFs in one CRS, later files over earlier ones, or stacks their bands with --separate, as gdalbuildvrt"
    )]
    BuildVrt {
        #[arg(short = 'o', long = "output", help = "the .vrt path")]
        output: PathBuf,
        #[arg(
            long,
            value_enum,
            help = "the pixel size from the files': highest, lowest or average, the default, as gdalbuildvrt -resolution"
        )]
        resolution: Option<ResolutionStrategy>,
        #[arg(
            long = "tr",
            conflicts_with = "resolution",
            help = "the pixel size, as gdalbuildvrt -tr with square pixels"
        )]
        pixel_size: Option<f64>,
        #[arg(
            long = "te",
            allow_hyphen_values = true,
            help = "minx,miny,maxx,maxy of the VRT in the files' crs, as gdalbuildvrt -te"
        )]
        extent: Option<String>,
        #[arg(
            long = "srcnodata",
            allow_hyphen_values = true,
            help = "the value of each band that is left out of the mosaic, comma separated, or none, as gdalbuildvrt -srcnodata"
        )]
        source_nodata: Option<String>,
        #[arg(
            long = "vrtnodata",
            allow_hyphen_values = true,
            help = "the nodata value each VRT band declares, comma separated, or none, as gdalbuildvrt -vrtnodata"
        )]
        vrt_nodata: Option<String>,
        #[arg(
            long,
            help = "one VRT band per band of each file instead of a mosaic, as gdalbuildvrt -separate"
        )]
        separate: bool,
        #[arg(required = true, help = "GeoTIFFs terrano reads, all in one crs")]
        files: Vec<PathBuf>,
    },
}

#[tokio::main]
async fn main() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // glibc keeps freed buffers under this size in up to 8 arenas per core instead of returning them
    unsafe {
        libc::mallopt(libc::M_MMAP_THRESHOLD, 1 << 20);
    }
    projicio_core::horizontal_shift_grid::search_proj_directories();
    let result = match Arguments::parse().command {
        Command::Run {
            layers,
            layer,
            bbox,
            crs,
            resolution,
            srcwin,
            outsize,
            bands,
            dtype,
            scale,
            nodata,
            t,
            resampling,
            tiff,
            output,
            rfc7946,
        } => {
            let query = RunQuery {
                bbox,
                crs,
                resolution,
                t,
                resampling,
                translate: TranslateQuery {
                    srcwin,
                    outsize,
                    bands,
                    dtype,
                    scale,
                    nodata,
                },
                rfc7946,
            };
            write_layer(&layers, &layer, query, tiff, &output).await
        }
        Command::Pyramid {
            layers,
            layer,
            bbox,
            min_zoom,
            max_zoom,
            t,
            shard,
            overviews_only,
            output,
        } => {
            let query = PyramidQuery {
                bbox,
                min_zoom,
                max_zoom,
                t,
                part: match overviews_only {
                    true => PyramidPart::Overviews,
                    false => PyramidPart::Shard(shard),
                },
            };
            write_pyramid(&layers, &layer, query, &output)
                .await
                .map(|written| println!("{written} tiles written to {}", output.display()))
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
                        resampling: None,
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
        Command::Accuracy {
            layers,
            layer,
            reference,
            property,
            t,
        } => {
            let query = AccuracyQuery {
                layer,
                reference,
                property,
                t,
            };
            accuracy_report(&layers, query)
                .await
                .map(|report| print!("{report}"))
        }
        Command::Segment {
            layers,
            layer,
            radius,
            range,
            min_size,
            labels,
            property,
            t,
            output,
        } => {
            let query = SegmentQuery {
                layer,
                radius,
                range,
                min_size,
                labels: labels
                    .zip(property)
                    .map(|(layer, property)| SegmentLabels { layer, property }),
                t,
            };
            write_segments(&layers, query, &output)
                .await
                .map(|report| println!("{report}"))
        }
        // the postgres client in a PG: info blocks on a runtime of its own, which panics on a tokio worker thread
        Command::Info { file, x, y } => {
            tokio::task::spawn_blocking(move || file_info(&file, x.as_deref().zip(y.as_deref())))
                .await
                .expect("info panicked")
                .map(|text| print!("{text}"))
        }
        Command::PixelInfo {
            file,
            x,
            y,
            geoloc,
            crs,
            bands,
        } => {
            let coordinates = match (geoloc, crs) {
                (_, Some(crs)) => PointCoordinates::Crs(crs),
                (true, None) => PointCoordinates::FileCrs,
                (false, None) => PointCoordinates::PixelLine,
            };
            pixel_values(&file, (x, y), coordinates, bands.as_deref())
                .map(|values| values.iter().for_each(|value| println!("{value}")))
        }
        Command::Convert { input, output } => Geodatabase::open(&input)
            .and_then(|geodatabase| {
                let layers = geodatabase.layers();
                let layers: Vec<&str> = layers.iter().map(String::as_str).collect();
                write_filegdb_geopackage(&geodatabase, &layers, &output)
            })
            .map(|written| {
                for table in written {
                    println!("{}: {} features", table.name, table.feature_count);
                }
            })
            .map_err(|e| e.to_string()),
        Command::TileIndex { output, files } => write_tile_index(&files, &output),
        Command::BuildVrt {
            output,
            resolution,
            pixel_size,
            extent,
            source_nodata,
            vrt_nodata,
            separate,
            files,
        } => {
            let query = BuildVrtQuery {
                resolution,
                pixel_size,
                extent,
                source_nodata,
                vrt_nodata,
                separate,
            };
            build_vrt(&files, &output, query)
        }
    };
    if let Err(message) = result {
        eprintln!("geoplumb: {message}");
        std::process::exit(1);
    }
}
