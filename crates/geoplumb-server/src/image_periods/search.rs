use std::cmp::Reverse;
use std::collections::BTreeMap;

use geoplumb::Bbox;
use geoplumb::elements::stac::parse_rfc3339;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::collections::{ImageCollection, ImageMeasure};

const DAY_MS: i64 = 86_400_000;

// the first and the last day, both included
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Period(pub [String; 2]);

impl Period {
    fn midnight(day: &str) -> Result<i64, String> {
        parse_rfc3339(&format!("{day}T00:00:00Z"))
            .map_err(|_| format!("{day:?} is not a day in the form 2026-06-30"))
    }

    pub(super) fn milliseconds(&self) -> Result<(i64, i64), String> {
        let [first, last] = &self.0;
        let (start, end) = (Period::midnight(first)?, Period::midnight(last)?);
        match start <= end {
            true => Ok((start, end + DAY_MS)),
            false => Err(format!(
                "the period {first} to {last} ends before it starts"
            )),
        }
    }
}

const ITEMS_PER_PAGE: usize = 100;

pub(super) fn search_url(
    collection: &ImageCollection,
    [west, south, east, north]: [f64; 4],
    Period([first, last]): &Period,
) -> String {
    format!(
        "{}/search?collections={}&bbox={west},{south},{east},{north}&datetime={first}T00:00:00Z/{last}T23:59:59Z&limit={ITEMS_PER_PAGE}",
        collection.api.trim_end_matches('/'),
        collection.collection
    )
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImageFile {
    pub url: String,
    pub(super) scale: f64,
    pub(super) offset: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FoundImage {
    id: String,
    platform: String,
    pub(super) taken_ms: i64,
    tile: Option<String>,
    processing: Option<String>,
    cloud_percent: f64,
    bounds: [f64; 4],
    // the bands of the measure in its order
    pub(super) bands: Vec<ImageFile>,
    pub(super) clear_cells: ImageFile,
}

impl FoundImage {
    pub fn files(&self) -> impl Iterator<Item = &ImageFile> {
        self.bands.iter().chain([&self.clear_cells])
    }

    pub(super) fn share_of(&self, region: [f64; 4]) -> f64 {
        let bbox = |[west, south, east, north]: [f64; 4]| Bbox::new(west, south, east, north);
        let area = |b: Bbox| b.width() * b.height();
        let region = bbox(region);
        bbox(self.bounds)
            .intersection(&region)
            .map_or(0.0, |common| area(common) / area(region))
    }
}

pub struct SearchPage {
    pub images: Vec<FoundImage>,
    pub next: Option<String>,
}

fn image_file(
    item: &Value,
    collection: &ImageCollection,
    asset: &str,
    is_band: bool,
) -> Result<Option<ImageFile>, String> {
    let described = &item["assets"][asset];
    let Some(url) = described["href"].as_str() else {
        return Ok(None);
    };
    let refuse = |reason: &str| Err(format!("asset {asset} of image {}: {reason}", item["id"]));
    let is_as_safe_as_the_api = url.starts_with("https://")
        || url.starts_with("http://") && collection.api.starts_with("http://");
    if !is_as_safe_as_the_api {
        return refuse("its address is not an https url");
    }
    if !is_band {
        return Ok(Some(ImageFile {
            url: url.to_string(),
            scale: 1.0,
            offset: 0.0,
        }));
    }
    let number = |name: &str| described["raster:bands"][0][name].as_f64();
    let (Some(scale), Some(offset)) = (number("scale"), number("offset")) else {
        return refuse("it has no scale and offset");
    };
    // earth-search subtracts the offset from sentinel-2-l2a cells and still lists it in raster:bands
    let is_applied = collection
        .offset_already_applied
        .as_ref()
        .is_some_and(|property| item["properties"][property] == true);
    Ok(Some(ImageFile {
        url: url.to_string(),
        scale,
        offset: if is_applied { 0.0 } else { offset },
    }))
}

fn found_image(
    item: &Value,
    collection: &ImageCollection,
    measure: &ImageMeasure,
) -> Result<Option<FoundImage>, String> {
    let properties = &item["properties"];
    let text = |name: &str| properties[name].as_str().map(str::to_string);
    let (Some(id), Some(datetime), Some(cloud_percent)) = (
        item["id"].as_str(),
        text("datetime"),
        properties["eo:cloud_cover"].as_f64(),
    ) else {
        return Ok(None);
    };
    let bounds: Vec<f64> = item["bbox"]
        .as_array()
        .map(|sides| sides.iter().filter_map(Value::as_f64).collect())
        .unwrap_or_default();
    let Ok(bounds) = <[f64; 4]>::try_from(bounds) else {
        return Ok(None);
    };
    let bands = measure
        .bands
        .iter()
        .map(|band| image_file(item, collection, &collection.bands[band], true))
        .collect::<Result<Option<Vec<_>>, _>>()?;
    let clear_cells = image_file(item, collection, collection.clear_cells.asset(), false)?;
    let (Some(bands), Some(clear_cells)) = (bands, clear_cells) else {
        return Ok(None);
    };
    Ok(Some(FoundImage {
        id: id.to_string(),
        platform: text("platform").unwrap_or_default(),
        taken_ms: parse_rfc3339(&datetime).map_err(|error| error.to_string())?,
        tile: text("grid:code"),
        processing: text("s2:processing_baseline"),
        cloud_percent,
        bounds,
        bands,
        clear_cells,
    }))
}

pub(super) fn read_search_page(
    collection: &ImageCollection,
    measure: &ImageMeasure,
    answer: &Value,
) -> Result<SearchPage, String> {
    let items = answer["features"]
        .as_array()
        .ok_or("the answer has no features")?;
    let mut images = Vec::new();
    for item in items {
        images.extend(found_image(item, collection, measure)?);
    }
    let next = answer["links"].as_array().and_then(|links| {
        let next = links.iter().find(|link| link["rel"] == "next")?;
        next["href"].as_str()
    });
    if let Some(next) = next
        && !next.starts_with(&format!("{}/", collection.api.trim_end_matches('/')))
    {
        return Err("the next page of the answer is at another address".into());
    }
    Ok(SearchPage {
        images,
        next: next.map(str::to_string),
    })
}

// one platform over one place, which can be several tiles of the archive
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Overpass {
    pub(super) taken_ms: i64,
    pub(super) images: Vec<FoundImage>,
}

const LONGEST_OVERPASS_MS: i64 = 20 * 60 * 1000;

fn without_older_processings(images: &mut Vec<FoundImage>) {
    let mut newest: BTreeMap<String, String> = BTreeMap::new();
    for image in images.iter() {
        if let (Some(tile), Some(processing)) = (&image.tile, &image.processing) {
            let known = newest.entry(tile.clone()).or_default();
            if *known < *processing {
                known.clone_from(processing);
            }
        }
    }
    images.retain(|image| match (&image.tile, &image.processing) {
        (Some(tile), Some(processing)) => newest[tile] == *processing,
        _ => true,
    });
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FoundOverpasses {
    pub(super) found: usize,
    pub(super) too_cloudy: usize,
    // the newest first
    pub(super) used: Vec<Overpass>,
}

pub(super) fn overpasses(mut images: Vec<FoundImage>, most_cloud_percent: f64) -> FoundOverpasses {
    images.sort_by(|a, b| (&a.platform, a.taken_ms, &a.id).cmp(&(&b.platform, b.taken_ms, &b.id)));
    let mut all: Vec<Overpass> = Vec::new();
    for image in images {
        match all.last_mut() {
            Some(overpass)
                if overpass.images[0].platform == image.platform
                    && image.taken_ms - overpass.taken_ms <= LONGEST_OVERPASS_MS =>
            {
                overpass.images.push(image);
            }
            _ => all.push(Overpass {
                taken_ms: image.taken_ms,
                images: vec![image],
            }),
        }
    }
    let found = all.len();
    for overpass in &mut all {
        without_older_processings(&mut overpass.images);
        overpass
            .images
            .retain(|image| image.cloud_percent <= most_cloud_percent);
    }
    all.retain(|overpass| !overpass.images.is_empty());
    all.sort_by_key(|overpass| Reverse(overpass.taken_ms));
    FoundOverpasses {
        found,
        too_cloudy: found - all.len(),
        used: all,
    }
}
