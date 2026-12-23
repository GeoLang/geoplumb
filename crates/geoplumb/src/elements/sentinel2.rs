use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::future::BoxFuture;
use terrano_core::{SampleFormat, TypedBand};

use crate::bands::{RasterBands, narrowed};
use crate::caps::{
    BandDtypes, BandKinds, Constraint, Crs, Dtype, RasterPattern, ResRange, SetField, ValueKind,
};
use crate::chunk::{Chunk, RasterChunk};
use crate::element::Source;
use crate::elements::cog::LevelSampling;
use crate::elements::dimap::text_at;
use crate::elements::file_stamp;
use crate::elements::jp2::{
    ChunkLayout, Jp2Tile, LevelGrid, chunked_constraint, chunked_grid, level_for,
};
use crate::elements::rpc::in_file;
use crate::elements::sentinel1::{finite, parsed};
use crate::elements::sentinel1_files::{ProductText, is_plain_file_name};
use crate::elements::stored_grid::MOST_CELLS_PER_READ;
use crate::elements::xml::Element;
use crate::error::{Error, Result};
use crate::resample::resampled_from_grid;
use crate::window::{Bbox, GridSpec, WindowReq};

// the spectral bands are in the order of esa's band_id, from 0
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Sentinel2Band {
    B01,
    B02,
    B03,
    B04,
    B05,
    B06,
    B07,
    B08,
    B8a,
    B09,
    B10,
    B11,
    B12,
    Aot,
    Wvp,
    Scl,
}

// metres, as gdal's SENTINEL2 driver puts the bands into its 10, 20 and 60 m datasets
const BANDS: [(Sentinel2Band, &str, u32); 16] = [
    (Sentinel2Band::B01, "B01", 60),
    (Sentinel2Band::B02, "B02", 10),
    (Sentinel2Band::B03, "B03", 10),
    (Sentinel2Band::B04, "B04", 10),
    (Sentinel2Band::B05, "B05", 20),
    (Sentinel2Band::B06, "B06", 20),
    (Sentinel2Band::B07, "B07", 20),
    (Sentinel2Band::B08, "B08", 10),
    (Sentinel2Band::B8a, "B8A", 20),
    (Sentinel2Band::B09, "B09", 60),
    (Sentinel2Band::B10, "B10", 60),
    (Sentinel2Band::B11, "B11", 20),
    (Sentinel2Band::B12, "B12", 20),
    (Sentinel2Band::Aot, "AOT", 10),
    (Sentinel2Band::Wvp, "WVP", 10),
    (Sentinel2Band::Scl, "SCL", 20),
];

// esa's SC_NODATA class
const SCL_NODATA: u8 = 0;

impl Sentinel2Band {
    pub fn name(self) -> &'static str {
        BANDS[self as usize].1
    }

    pub fn resolution(self) -> u32 {
        BANDS[self as usize].2
    }

    fn value_kind(self) -> ValueKind {
        match self {
            Sentinel2Band::Scl => ValueKind::Categorical,
            _ => ValueKind::Continuous,
        }
    }

    fn dtype(self) -> Dtype {
        match self {
            Sentinel2Band::Scl => Dtype::U8 {
                nodata: Some(SCL_NODATA),
            },
            _ => Dtype::F32,
        }
    }
}

struct ProcessingLevel {
    name: &'static str,
    metadata_file: &'static str,
    product_root: &'static str,
    tile_root: &'static str,
    reflectance_quantification: &'static str,
    offset_list: &'static str,
    offset: &'static str,
    images_named_by_resolution: bool,
}

const PROCESSING_LEVELS: [ProcessingLevel; 2] = [
    ProcessingLevel {
        name: "L1C",
        metadata_file: "MTD_MSIL1C.xml",
        product_root: "Level-1C_User_Product",
        tile_root: "Level-1C_Tile_ID",
        reflectance_quantification: "QUANTIFICATION_VALUE",
        offset_list: "Radiometric_Offset_List",
        offset: "RADIO_ADD_OFFSET",
        images_named_by_resolution: false,
    },
    ProcessingLevel {
        name: "L2A",
        metadata_file: "MTD_MSIL2A.xml",
        product_root: "Level-2A_User_Product",
        tile_root: "Level-2A_Tile_ID",
        reflectance_quantification: "QUANTIFICATION_VALUES_LIST.BOA_QUANTIFICATION_VALUE",
        offset_list: "BOA_ADD_OFFSET_VALUES_LIST",
        offset: "BOA_ADD_OFFSET",
        images_named_by_resolution: true,
    },
];

impl ProcessingLevel {
    fn image_suffix(&self, band: Sentinel2Band) -> String {
        match self.images_named_by_resolution {
            true => format!("_{}_{}m", band.name(), band.resolution()),
            false => format!("_{}", band.name()),
        }
    }
}

const GRANULES: &str = "GRANULE";

pub fn is_sentinel2_product(directory: &Path) -> bool {
    PROCESSING_LEVELS
        .iter()
        .map(|level| level.metadata_file)
        .chain([GRANULES])
        .any(|entry| directory.join(entry).exists())
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CountScaling {
    pub offset: f64,
    pub quantification: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Sentinel2Image {
    pub band: Sentinel2Band,
    pub path: PathBuf,
    pub columns: usize,
    pub rows: usize,
    pub origin_x: f64,
    pub origin_y: f64,
    pub scaling: Option<CountScaling>,
}

impl Sentinel2Image {
    fn pixel_size(&self) -> f64 {
        f64::from(self.band.resolution())
    }
}

#[derive(Debug)]
pub struct Sentinel2Product {
    pub level: &'static str,
    pub satellite: String,
    pub sensing_start: String,
    pub baseline: String,
    pub crs: Crs,
    pub nodata: f64,
    pub saturated: f64,
    pub images: Vec<Sentinel2Image>,
    metadata_files: [PathBuf; 2],
}

fn requires_offsets(file: &Path, baseline: &str) -> Result<bool> {
    let major = baseline
        .split_once('.')
        .filter(|(_, minor)| minor.parse::<u8>().is_ok())
        .and_then(|(major, _)| major.parse().ok());
    match major {
        Some(2 | 3) => Ok(false),
        Some(4 | 5) => Ok(true),
        _ => Err(in_file(
            file,
            format!(
                "has PROCESSING_BASELINE {baseline:?}, and sentinel2 knows the reflectance of 02.xx to 05.xx"
            ),
        )),
    }
}

fn special_value(characteristics: &Element, file: &Path, name: &str) -> Result<f64> {
    let special = characteristics
        .children_named("Special_Values")
        .find(|special| {
            special
                .child("SPECIAL_VALUE_TEXT")
                .is_some_and(|text| text.text.trim() == name)
        })
        .ok_or_else(|| in_file(file, format!("has no {name} in its Special_Values")))?;
    finite(special, file, "SPECIAL_VALUE_INDEX")
}

fn quantification(characteristics: &Element, file: &Path, path: &str) -> Result<f64> {
    match finite(characteristics, file, path)? {
        value if value > 0.0 => Ok(value),
        value => Err(in_file(file, format!("has {path} {value}, not above 0"))),
    }
}

fn with_attribute<'a>(
    parent: &'a Element,
    file: &Path,
    name: &str,
    (attribute, value): (&str, u32),
) -> Result<&'a Element> {
    parent
        .children
        .iter()
        .find(|child| {
            child.name == name
                && child
                    .attribute(attribute)
                    .is_some_and(|text| text.trim().parse() == Ok(value))
        })
        .ok_or_else(|| in_file(file, format!("has no {name} with {attribute} {value}")))
}

struct ImageCharacteristics<'a> {
    level: &'static ProcessingLevel,
    file: &'a Path,
    characteristics: &'a Element,
    requires_offsets: bool,
}

impl ImageCharacteristics<'_> {
    fn scaling(&self, band: Sentinel2Band) -> Result<Option<CountScaling>> {
        let quantification = |path: &str| quantification(self.characteristics, self.file, path);
        let without_offset = |path: &str| {
            Ok(Some(CountScaling {
                offset: 0.0,
                quantification: quantification(path)?,
            }))
        };
        match band {
            Sentinel2Band::Scl => Ok(None),
            Sentinel2Band::Aot => {
                without_offset("QUANTIFICATION_VALUES_LIST.AOT_QUANTIFICATION_VALUE")
            }
            Sentinel2Band::Wvp => {
                without_offset("QUANTIFICATION_VALUES_LIST.WVP_QUANTIFICATION_VALUE")
            }
            _ => Ok(Some(CountScaling {
                offset: self.offset(band)?,
                quantification: quantification(self.level.reflectance_quantification)?,
            })),
        }
    }

    fn offset(&self, band: Sentinel2Band) -> Result<f64> {
        let Some(offsets) = self.characteristics.child(self.level.offset_list) else {
            return match self.requires_offsets {
                true => Err(in_file(
                    self.file,
                    format!(
                        "has no {}, which processing baselines from 04.00 on have",
                        self.level.offset_list
                    ),
                )),
                false => Ok(0.0),
            };
        };
        let name = self.level.offset;
        let offset = with_attribute(offsets, self.file, name, ("band_id", band as u32))?;
        let text = offset.text.trim();
        text.parse()
            .ok()
            .filter(|value: &f64| value.is_finite())
            .ok_or_else(|| in_file(self.file, format!("has {name} {text:?}")))
    }
}

struct ImageGrid {
    columns: usize,
    rows: usize,
    origin_x: f64,
    origin_y: f64,
}

fn image_grid(geocoding: &Element, file: &Path, resolution: u32) -> Result<ImageGrid> {
    let size = with_attribute(geocoding, file, "Size", ("resolution", resolution))?;
    let position = with_attribute(geocoding, file, "Geoposition", ("resolution", resolution))?;
    let steps = (
        finite(position, file, "XDIM")?,
        finite(position, file, "YDIM")?,
    );
    let pixel_size = f64::from(resolution);
    if steps != (pixel_size, -pixel_size) {
        return Err(in_file(
            file,
            format!("has pixels of {steps:?} m in the grid of {resolution} m"),
        ));
    }
    Ok(ImageGrid {
        columns: parsed(size, file, "NCOLS")?,
        rows: parsed(size, file, "NROWS")?,
        origin_x: finite(position, file, "ULX")?,
        origin_y: finite(position, file, "ULY")?,
    })
}

struct ListedImages<'a> {
    granule: &'a str,
    images: Vec<&'a str>,
}

fn listed_images<'a>(organisation: &'a Element, file: &Path) -> Result<ListedImages<'a>> {
    let granules: Vec<&Element> = organisation
        .children_named("Granule_List")
        .flat_map(|list| list.children_named("Granule"))
        .collect();
    let [granule] = granules.as_slice() else {
        return Err(in_file(
            file,
            format!(
                "lists {} granules, and sentinel2 reads products of one, the format since December 2016",
                granules.len()
            ),
        ));
    };
    let images: Vec<&str> = granule
        .children_named("IMAGE_FILE")
        .map(|image| image.text.trim())
        .collect();
    let mut directories = images.iter().map(|image| {
        let mut parts = image.split('/');
        match (parts.next(), parts.next()) {
            (Some(GRANULES), Some(granule)) if image.split('/').all(is_plain_file_name) => {
                Ok(granule)
            }
            _ => Err(in_file(
                file,
                format!("lists IMAGE_FILE {image:?}, which is no plain path in {GRANULES}"),
            )),
        }
    });
    let granule = directories
        .next()
        .ok_or_else(|| in_file(file, "lists no IMAGE_FILE".to_string()))??;
    for directory in directories {
        if directory? != granule {
            return Err(in_file(
                file,
                "lists the images of one granule in two directories".to_string(),
            ));
        }
    }
    Ok(ListedImages { granule, images })
}

impl Sentinel2Product {
    pub fn open(directory: &Path) -> Result<Sentinel2Product> {
        let level = PROCESSING_LEVELS
            .iter()
            .find(|level| directory.join(level.metadata_file).exists())
            .ok_or_else(|| {
                in_file(
                    directory,
                    format!(
                        "has no {}, so it is no Sentinel-2 product of the format since December 2016 or a part of it is missing",
                        PROCESSING_LEVELS.each_ref().map(|level| level.metadata_file).join(" or ")
                    ),
                )
            })?;
        let metadata = ProductText::read(&directory.join(level.metadata_file))?;
        let file = &metadata.location;
        let root = metadata.root_named(level.product_root)?;
        let section = |path: &str| {
            root.path_ignoring_case(path)
                .ok_or_else(|| in_file(file, format!("has no {path}")))
        };
        let information = section("General_Info.Product_Info")?;
        let characteristics = section("General_Info.Product_Image_Characteristics")?;
        let baseline = text_at(information, file, "PROCESSING_BASELINE")?;
        let image_characteristics = ImageCharacteristics {
            level,
            file,
            characteristics,
            requires_offsets: requires_offsets(file, baseline)?,
        };
        let listed = listed_images(
            section("General_Info.Product_Info.Product_Organisation")?,
            file,
        )?;

        let granule = directory.join(GRANULES).join(listed.granule);
        let tile_metadata = ProductText::read(&granule.join("MTD_TL.xml"))?;
        let tile_file = &tile_metadata.location;
        let tile_root = tile_metadata.root_named(level.tile_root)?;
        let geocoding = tile_root
            .path_ignoring_case("Geometric_Info.Tile_Geocoding")
            .ok_or_else(|| {
                in_file(
                    tile_file,
                    "has no Geometric_Info.Tile_Geocoding".to_string(),
                )
            })?;
        let crs = Crs::parse(text_at(geocoding, tile_file, "HORIZONTAL_CS_CODE")?)
            .map_err(|e| in_file(tile_file, e.to_string()))?;

        let mut images = Vec::new();
        for (band, _, resolution) in BANDS {
            let suffix = level.image_suffix(band);
            let Some(image) = listed.images.iter().find(|image| image.ends_with(&suffix)) else {
                continue;
            };
            let grid = image_grid(geocoding, tile_file, resolution)?;
            images.push(Sentinel2Image {
                band,
                path: directory.join(format!("{image}.jp2")),
                columns: grid.columns,
                rows: grid.rows,
                origin_x: grid.origin_x,
                origin_y: grid.origin_y,
                scaling: image_characteristics.scaling(band)?,
            });
        }
        Ok(Sentinel2Product {
            level: level.name,
            satellite: text_at(information, file, "Datatake.SPACECRAFT_NAME")?.to_string(),
            sensing_start: text_at(information, file, "PRODUCT_START_TIME")?.to_string(),
            baseline: baseline.to_string(),
            crs,
            nodata: special_value(characteristics, file, "NODATA")?,
            saturated: special_value(characteristics, file, "SATURATED")?,
            images,
            metadata_files: [file.clone(), tile_file.clone()],
        })
    }

    fn image(&self, band: Sentinel2Band) -> Result<&Sentinel2Image> {
        self.images
            .iter()
            .find(|image| image.band == band)
            .ok_or_else(|| {
                let present: Vec<&str> =
                    self.images.iter().map(|image| image.band.name()).collect();
                in_file(
                    &self.metadata_files[0],
                    format!(
                        "lists no {} image at {} m, this {} product has {}",
                        band.name(),
                        band.resolution(),
                        self.level,
                        present.join(", ")
                    ),
                )
            })
    }
}

struct BandImage {
    image: Sentinel2Image,
    pixels: Jp2Tile,
}

impl BandImage {
    fn open(image: &Sentinel2Image) -> Result<BandImage> {
        if !image.path.exists() {
            return Err(in_file(
                &image.path,
                "is listed in the product's metadata and missing, the product is cut short"
                    .to_string(),
            ));
        }
        let pixels = Jp2Tile::open(&image.path)?;
        let expected_format = match image.scaling {
            Some(_) => SampleFormat::U16,
            None => SampleFormat::U8,
        };
        if pixels.bands() != 1 || pixels.format() != expected_format {
            return Err(in_file(
                &image.path,
                format!(
                    "has {} bands of {}, and {} is one band of {}",
                    pixels.bands(),
                    pixels.format().name(),
                    image.band.name(),
                    expected_format.name()
                ),
            ));
        }
        let size = pixels.levels()[0];
        if (size.columns, size.rows) != (image.columns, image.rows) {
            return Err(in_file(
                &image.path,
                format!(
                    "is {} x {} pixels, and the tile metadata has {} x {}",
                    size.columns, size.rows, image.columns, image.rows
                ),
            ));
        }
        Ok(BandImage {
            image: image.clone(),
            pixels,
        })
    }

    fn level_for(&self, resolution: f64) -> LevelGrid {
        let levels = self.pixels.levels();
        let readable = match self.image.band.value_kind() {
            // the lower resolutions of a JPEG 2000 file are wavelet averages, which are no class codes
            ValueKind::Categorical => &levels[..1],
            _ => levels,
        };
        level_for(readable, self.image.pixel_size(), resolution)
    }
}

struct Images {
    crs: Crs,
    nodata: f64,
    saturated: f64,
    base: GridSpec,
    bands: Vec<BandImage>,
}

impl Images {
    fn converted(&self, counts: &TypedBand, scaling: CountScaling) -> Result<TypedBand> {
        let values = counts
            .to_raster()?
            .data()
            .iter()
            .map(
                |&count| match count == self.nodata || count == self.saturated {
                    true => f64::NAN,
                    false => (count + scaling.offset) / scaling.quantification,
                },
            )
            .collect();
        narrowed(Dtype::F32, counts.width(), counts.height(), 1.0, values)
    }

    fn read_strip(
        &self,
        band: &BandImage,
        level: usize,
        strip: &LevelSampling,
    ) -> Result<RasterBands> {
        let (columns, rows) = (&strip.columns, &strip.rows);
        let first = (columns.read_start, rows.read_start);
        let size = (columns.read_len, rows.read_len);
        let window = match (size, band.image.scaling) {
            ((0, _) | (_, 0), _) => {
                narrowed(band.image.band.dtype(), size.0, size.1, 1.0, Vec::new())?
            }
            (_, Some(scaling)) => {
                let counts = band.pixels.read_window(level, first, size, None)?;
                self.converted(&counts[0], scaling)?
            }
            (_, None) => band
                .pixels
                .read_window(level, first, size, Some(SCL_NODATA.into()))?
                .remove(0),
        };
        let kind = band.image.band.value_kind();
        RasterBands::new(vec![strip.output_band(&window, kind)?])
    }

    fn read_on_own_grid(&self, band: &BandImage, req: &WindowReq) -> Result<RasterChunk> {
        let image = &band.image;
        let grid = band.level_for(req.resolution);
        let sampling = grid.sampling((image.origin_x, image.origin_y), req);
        let most_rows_read = MOST_CELLS_PER_READ / sampling.columns.read_len.max(1);
        let bands = sampling.in_strips(most_rows_read, |strip| {
            self.read_strip(band, usize::from(grid.reduce), strip)
        })?;
        Ok(RasterChunk {
            bands,
            bbox: req.bbox,
            resolution: req.resolution,
            crs: self.crs.clone(),
        })
    }

    fn read_band(&self, band: &BandImage, req: &WindowReq) -> Result<TypedBand> {
        let image = &band.image;
        let chunk = match image.pixel_size() > self.base.base_resolution {
            false => self.read_on_own_grid(band, req)?,
            true => resampled_from_grid(
                req,
                (image.origin_x, image.origin_y),
                band.level_for(req.resolution).pixel_width,
                &BandKinds::from(image.band.value_kind()),
                |source| self.read_on_own_grid(band, source),
            )?,
        };
        Ok(chunk.bands.into_bands().remove(0))
    }
}

pub struct Sentinel2Src {
    images: Arc<Images>,
    chunk_layout: Option<ChunkLayout>,
    extent: Bbox,
    identity: String,
}

impl Sentinel2Src {
    pub fn open(directory: &Path, bands: &[Sentinel2Band]) -> Result<Sentinel2Src> {
        let product = Sentinel2Product::open(directory)?;
        let opened = bands
            .iter()
            .map(|&band| BandImage::open(product.image(band)?))
            .collect::<Result<Vec<BandImage>>>()?;
        let finest = opened
            .iter()
            .min_by_key(|band| band.image.band.resolution())
            .ok_or_else(|| Error::Source("a sentinel2 source has at least one band".into()))?;
        let image = &finest.image;
        let (origin_x, origin_y, pixel_size) = (image.origin_x, image.origin_y, image.pixel_size());
        let chunk_layout = finest.pixels.chunk_layout();
        let extent = Bbox::new(
            origin_x,
            origin_y - image.rows as f64 * pixel_size,
            origin_x + image.columns as f64 * pixel_size,
            origin_y,
        );
        let base = chunked_grid(chunk_layout, (origin_x, origin_y), pixel_size);
        let files: Vec<String> = product
            .metadata_files
            .iter()
            .chain(opened.iter().map(|band| &band.image.path))
            .map(|path| format!("{} {}", path.display(), file_stamp(path)))
            .collect();
        Ok(Sentinel2Src {
            identity: format!("Sentinel2Src {}", files.join(" ")),
            chunk_layout,
            extent,
            images: Arc::new(Images {
                crs: product.crs,
                nodata: product.nodata,
                saturated: product.saturated,
                base,
                bands: opened,
            }),
        })
    }
}

impl Source for Sentinel2Src {
    fn identity(&self) -> String {
        self.identity.clone()
    }

    fn constraint(&self) -> Constraint {
        let bands = || self.images.bands.iter().map(|band| band.image.band);
        chunked_constraint(self.chunk_layout, |chunk_px| RasterPattern {
            dtypes: SetField::one(BandDtypes::from_bands(
                bands().map(Sentinel2Band::dtype).collect(),
            )),
            bands: SetField::one(self.images.bands.len() as u16),
            crs: SetField::one(self.images.crs.clone()),
            resolution: ResRange::at_least(self.images.base.base_resolution),
            chunk_px,
            value_kinds: SetField::one(BandKinds::from_bands(
                bands().map(Sentinel2Band::value_kind).collect(),
            )),
            masked: SetField::one(false),
        })
    }

    fn grid(&self) -> GridSpec {
        self.images.base
    }

    fn extent(&self) -> Option<Bbox> {
        Some(self.extent)
    }

    fn read<'a>(&'a self, req: &'a WindowReq) -> BoxFuture<'a, Result<Chunk>> {
        let images = Arc::clone(&self.images);
        let req = *req;
        Box::pin(crate::engine::offload(move || {
            let bands = images
                .bands
                .iter()
                .map(|band| images.read_band(band, &req))
                .collect::<Result<Vec<TypedBand>>>()?;
            Ok(Chunk::Raster(RasterChunk {
                bands: RasterBands::new(bands)?,
                bbox: req.bbox,
                resolution: req.resolution,
                crs: images.crs.clone(),
            }))
        }))
    }
}
