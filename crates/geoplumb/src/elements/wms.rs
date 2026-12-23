use std::sync::Arc;

use futures::future::BoxFuture;

use crate::caps::{Constraint, Crs};
use crate::chunk::{Chunk, RasterChunk};
use crate::element::Source;
use crate::elements::RemoteRange;
use crate::elements::tile_service::{
    decoded_image, gdal_true, image_constraint, query_value, u8_bands, url_with_parameter,
};
use crate::error::{Error, Result};
use crate::window::{Bbox, GridSpec, WindowReq};

// gdal's WMS: url opens as an image 1024 << 20 pixels on its longer side, read in 1024 pixel blocks
const BLOCK_PX: u32 = 1024;
const LONGER_SIDE_PX: f64 = 1024.0 * (1 << 20) as f64;

struct WmsService {
    get_map_url: String,
    crs_parameter: String,
    transparent: bool,
    northing_first: bool,
    crs: Crs,
    extent: Bbox,
    base_resolution: f64,
}

pub struct WmsSrc {
    service: Arc<WmsService>,
}

fn version_number(version: &str) -> Result<u32> {
    // gdal's VersionStringToInt
    let parts = version
        .split('.')
        .map(|part| part.parse::<u32>())
        .collect::<core::result::Result<Vec<u32>, _>>()
        .map_err(|_| Error::Source(format!("wms version {version:?} is not numbers and dots")))?;
    Ok(parts
        .iter()
        .chain(std::iter::repeat(&0))
        .take(4)
        .fold(0, |number, part| number * 100 + part))
}

fn parsed_bbox(text: &str, northing_first: bool) -> Result<Bbox> {
    let numbers = text
        .split(',')
        .map(|number| number.trim().parse::<f64>())
        .collect::<core::result::Result<Vec<f64>, _>>()
        .map_err(|_| Error::Source(format!("bbox {text:?} is not four numbers")))?;
    let bbox = match (numbers.as_slice(), northing_first) {
        (&[min_y, min_x, max_y, max_x], true) => Bbox::new(min_x, min_y, max_x, max_y),
        (&[min_x, min_y, max_x, max_y], false) => Bbox::new(min_x, min_y, max_x, max_y),
        _ => return Err(Error::Source(format!("bbox {text:?} is not four numbers"))),
    };
    if bbox.max_x <= bbox.min_x || bbox.max_y <= bbox.min_y {
        return Err(Error::Source(format!("bbox {text:?} is empty")));
    }
    Ok(bbox)
}

impl WmsSrc {
    pub fn open(url: &str) -> Result<Self> {
        let named = |e: Error| Error::Source(format!("{url}: {e}"));
        WmsSrc::from_url(url).map_err(named)
    }

    fn from_url(url: &str) -> Result<Self> {
        let gdal_extensions = ["OVERVIEWCOUNT", "TILESIZE", "MINRESOLUTION", "BBOXORDER"];
        if let Some(key) = gdal_extensions
            .iter()
            .find(|key| query_value(url, key).is_some())
        {
            return Err(Error::Source(format!(
                "{key} is a gdal extension geoplumb leaves at gdal's default"
            )));
        }
        let required = |key: &str| {
            query_value(url, key).ok_or_else(|| Error::Source(format!("the url names no {key}")))
        };
        let version = query_value(url, "VERSION").unwrap_or("1.1.1");
        let crs_key = match version_number(version)? >= version_number("1.3.0")? {
            true => "CRS",
            false => "SRS",
        };
        let crs_text = required(crs_key)?;
        let (crs, northing_first) = match crs_text.eq_ignore_ascii_case("CRS:84") {
            true => (Crs::wgs84(), false),
            false => {
                let crs = Crs::parse(crs_text)?;
                let northing_first = crs_key == "CRS" && crs.lists_northing_first()?;
                (crs, northing_first)
            }
        };
        let extent = parsed_bbox(required("BBOX")?, northing_first)?;
        let transparent = query_value(url, "TRANSPARENT").is_some_and(gdal_true);
        let default_format = match transparent {
            true => "image/png",
            false => "image/jpeg",
        };
        let format = query_value(url, "FORMAT").unwrap_or(default_format);
        let layers = query_value(url, "LAYERS").unwrap_or("");
        let styles = query_value(url, "STYLES").unwrap_or("");
        let removed = [
            "VERSION",
            "REQUEST",
            "LAYERS",
            "SRS",
            "CRS",
            "BBOX",
            "FORMAT",
            "TRANSPARENT",
            "STYLES",
            "WIDTH",
            "HEIGHT",
        ];
        let mut get_map_url = removed.iter().fold(url.to_string(), |url, key| {
            url_with_parameter(&url, key, None)
        });
        if get_map_url.ends_with('&') {
            get_map_url.pop();
        }
        if !get_map_url.ends_with(['?', '&']) {
            get_map_url.push('&');
        }
        get_map_url += "request=GetMap";
        if !get_map_url.to_ascii_lowercase().contains("service=") {
            get_map_url += "&service=WMS";
        }
        get_map_url +=
            &format!("&version={version}&layers={layers}&styles={styles}&format={format}");
        Ok(WmsSrc {
            service: Arc::new(WmsService {
                get_map_url,
                crs_parameter: format!("&{}={crs_text}", crs_key.to_ascii_lowercase()),
                transparent,
                northing_first,
                crs,
                base_resolution: extent.width().max(extent.height()) / LONGER_SIDE_PX,
                extent,
            }),
        })
    }
}

impl WmsService {
    fn bands(&self) -> u16 {
        // gdal's WMS: url has an alpha band only with TRANSPARENT
        match self.transparent {
            true => 4,
            false => 3,
        }
    }

    fn get_map(&self, url: &str, size: (usize, usize)) -> Result<Option<Vec<Vec<u8>>>> {
        let named = |e: Error| Error::Source(format!("{url}: {e}"));
        let bytes = RemoteRange::new(url)
            .map_err(named)?
            .read_object(u64::MAX)
            .map_err(|e| named(e.into()))?
            .ok_or_else(|| named(Error::Source("not found".into())))?;
        // gdal's WMS driver fills a block answered 204, which has no body, with zeros
        if bytes.is_empty() {
            return Ok(None);
        }
        let image = decoded_image(&bytes).map_err(named)?;
        if (image.width, image.height) != size {
            return Err(named(Error::Source(format!(
                "the image is {} x {} pixels",
                image.width, image.height
            ))));
        }
        Ok(Some(image.band_planes(self.bands())))
    }

    fn read_chunk(&self, req: &WindowReq) -> Result<RasterChunk> {
        let columns = (req.bbox.width() / req.resolution).round() as usize;
        let rows = (req.bbox.height() / req.resolution).round() as usize;
        // gdal clamps a block request at the image's right and bottom edge
        let columns_inside =
            ((self.extent.max_x - req.bbox.min_x) / req.resolution).round() as usize;
        let rows_inside = ((req.bbox.max_y - self.extent.min_y) / req.resolution).round() as usize;
        let (requested_columns, max_x) = match columns_inside < columns {
            true => (columns_inside, self.extent.max_x),
            false => (columns, req.bbox.max_x),
        };
        let (requested_rows, min_y) = match rows_inside < rows {
            true => (rows_inside, self.extent.min_y),
            false => (rows, req.bbox.min_y),
        };
        let (min_x, max_y) = (req.bbox.min_x, req.bbox.max_y);
        let corners = match self.northing_first {
            true => [min_y, min_x, max_y, max_x],
            false => [min_x, min_y, max_x, max_y],
        };
        let bbox = corners.map(|corner| format!("{corner:.8}")).join(",");
        let transparent = match self.transparent {
            true => "TRUE",
            false => "FALSE",
        };
        let url = format!(
            "{}&width={requested_columns}&height={requested_rows}&bbox={bbox}{}&transparent={transparent}",
            self.get_map_url, self.crs_parameter
        );
        let mut planes = vec![vec![0; columns * rows]; usize::from(self.bands())];
        let image_planes = match requested_columns == 0 || requested_rows == 0 {
            true => None,
            false => self.get_map(&url, (requested_columns, requested_rows))?,
        };
        for (plane, image_plane) in planes.iter_mut().zip(image_planes.into_iter().flatten()) {
            for (row, image_row) in image_plane.chunks_exact(requested_columns).enumerate() {
                plane[row * columns..row * columns + requested_columns].copy_from_slice(image_row);
            }
        }
        Ok(RasterChunk {
            bands: u8_bands(planes, columns, req.resolution)?,
            bbox: req.bbox,
            resolution: req.resolution,
            crs: self.crs.clone(),
        })
    }
}

impl Source for WmsSrc {
    fn identity(&self) -> String {
        let service = &self.service;
        format!(
            "WmsSrc url={}{} transparent={} extent={:?}",
            service.get_map_url, service.crs_parameter, service.transparent, service.extent
        )
    }

    fn identity_names_data_version(&self) -> bool {
        false
    }

    fn constraint(&self) -> Constraint {
        let service = &self.service;
        image_constraint(
            &service.crs,
            service.bands(),
            service.base_resolution,
            BLOCK_PX,
        )
    }

    fn grid(&self) -> GridSpec {
        let service = &self.service;
        GridSpec {
            origin_x: service.extent.min_x,
            origin_y: service.extent.max_y,
            base_resolution: service.base_resolution,
            chunk_px: BLOCK_PX,
            chunk_px_halving_levels: 0,
        }
    }

    fn extent(&self) -> Option<Bbox> {
        Some(self.service.extent)
    }

    fn read<'a>(&'a self, req: &'a WindowReq) -> BoxFuture<'a, Result<Chunk>> {
        let service = self.service.clone();
        let req = *req;
        Box::pin(async move {
            crate::engine::offload(move || service.read_chunk(&req).map(Chunk::Raster)).await
        })
    }
}
