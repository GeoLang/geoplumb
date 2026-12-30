//! stac collection source: pulls search the api lazily, in two-degree
//! blocks kept in a bounded lru, so coverage is not bound to
//! the bbox given at open. open searches that bbox once to anchor the
//! grid, crs and band count on the most recent item. items are filtered
//! to the anchor band counts, an item on another crs is read on its own
//! grid and warped onto the anchor grid, searches follow `next` links to
//! the end, each item's cog assets open lazily over http range requests,
//! and a pull mosaics its items most-recent-first, band by band. a search
//! may name several assets (collections like sentinel-2 spread bands
//! across per-band cogs): an item is kept only when every asset is
//! present, and a pull reads them all, bands concatenated in asset order.
//! item reads, and the asset reads within an item, run in parallel, asset
//! reads capped across every pull in the process.
//!
//! a pull may carry its own interval, which overrides the search's
//! `datetime` for that pull: blocks are searched, and their item sets
//! kept, per interval, so one source serves any number of instants. the
//! rfc 3339 side of `TimeInterval` lives here, the only place that speaks
//! it

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex, OnceLock, Weak};

use crate::bands::{RasterBands, absent_band, gathered, narrowed};
use crate::caps::{
    BandDtypes, BandKinds, CapsPattern, CapsSet, Constraint, Crs, Dtype, RasterPattern, ResRange,
    SetField, ValueKind,
};
use crate::chunk::{Chunk, RasterChunk};
use crate::element::Source;
use crate::elements::antimeridian::split_at_antimeridian;
use crate::elements::cog::{CogGrid, CogRead, band_count, cog_dtype, pixel_grid, read_chunk};
use crate::elements::mask::mask_by_quality;
use crate::elements::remote::{RemoteRange, SasToken, SasTokenService};
use crate::elements::reproject::{inverse_window, local_scale, warp_to_grid};
use crate::engine::align_outward;
use crate::error::{Error, Result};
use crate::resample::resampled_from_grid;
use crate::window::{Bbox, GridSpec, TimeInterval, WindowReq};
use futures::future::BoxFuture;
use projicio_core::Coord3d;
use terrano_core::{CogReader, GapFill, GeoTiffMetadata, RangeRead, SunPosition};

/// lon/lat side of one search block. two degrees keeps a glo-30 block
/// (one item per degree square) far under the default page limit
const BLOCK_DEG: f64 = 2.0;

/// cold block searches one pull may trigger. a window past this cap is
/// asking for a mosaic of thousands of items anyway, fail loud instead
const MAX_BLOCK_SEARCHES: usize = 32;

/// features one search may accumulate across its pages, for the same
/// reason: past this the mosaic is not something a pull should be doing
const MAX_SEARCH_ITEMS: usize = 1000;

/// segments each bbox edge is cut into before converting it to the other
/// crs, item footprint and pull window alike. two corners alone lose
/// kilometres off a rotated one
const BBOX_EDGE_SEGMENTS: usize = 16;

/// a bbox as points along its four edges, which is what a converted
/// envelope needs to keep the ground the corners alone cut off
fn densified_edges(min_x: f64, min_y: f64, max_x: f64, max_y: f64) -> Vec<Coord3d> {
    let mut edges = Vec::with_capacity(4 * (BBOX_EDGE_SEGMENTS + 1));
    for step in 0..=BBOX_EDGE_SEGMENTS {
        let along = step as f64 / BBOX_EDGE_SEGMENTS as f64;
        let x = min_x + (max_x - min_x) * along;
        let y = min_y + (max_y - min_y) * along;
        edges.extend([
            Coord3d::new(x, min_y, 0.0),
            Coord3d::new(x, max_y, 0.0),
            Coord3d::new(min_x, y, 0.0),
            Coord3d::new(max_x, y, 0.0),
        ]);
    }
    edges
}

/// completed block searches retained by one source
const MAX_CACHED_SEARCHES: usize = 256;

/// item references retained across one source's completed searches
const MAX_CACHED_SEARCH_MATCHES: usize = 8192;

/// asset reads in flight across every pull in the process, and the items
/// one fill or fold wave reads. each asset read is blocking http offloaded
/// to the runtime's blocking pool, so without a shared cap n concurrent
/// pulls would stack n windows' worth of threads
pub const MAX_PARALLEL_ITEM_READS: usize = 64;

static ASSET_READ_PERMITS: LazyLock<tokio::sync::Semaphore> =
    LazyLock::new(|| tokio::sync::Semaphore::new(MAX_PARALLEL_ITEM_READS));

/// epoch milliseconds from an rfc 3339 timestamp, the form stac item and
/// search datetimes take: a date, `T`, a time, optional fractional
/// seconds past the second, and `Z` or a `+hh:mm` utc offset
pub fn parse_rfc3339(s: &str) -> Result<i64> {
    parse_ms(s).ok_or_else(|| Error::Source(format!("not an rfc 3339 timestamp: {s}")))
}

/// the inverse, always utc, fractional seconds only when there are any
pub fn format_rfc3339(ms: i64) -> String {
    let (y, m, d) = civil_from_days(ms.div_euclid(86_400_000));
    let ms_of_day = ms.rem_euclid(86_400_000);
    let (s, milli) = (ms_of_day / 1000, ms_of_day % 1000);
    let (h, mi, sec) = (s / 3600, s / 60 % 60, s % 60);
    let date = format!("{y:04}-{m:02}-{d:02}T{h:02}:{mi:02}:{sec:02}");
    match milli {
        0 => format!("{date}Z"),
        _ => format!("{date}.{milli:03}Z"),
    }
}

/// the rfc 3339 face of the engine's time interval. it sits here because
/// the search string is the only place geoplumb speaks rfc 3339
impl TimeInterval {
    /// an rfc 3339 `start/end` interval, the form stac's `datetime` takes
    pub fn parse(s: &str) -> Result<TimeInterval> {
        let (start, end) = s
            .split_once('/')
            .ok_or_else(|| Error::Source(format!("not an rfc 3339 interval: {s}")))?;
        let interval = TimeInterval::new(parse_rfc3339(start)?, parse_rfc3339(end)?);
        if interval.end_ms < interval.start_ms {
            return Err(Error::Source(format!(
                "time interval {s} ends before it starts"
            )));
        }
        Ok(interval)
    }

    /// the `datetime` a search carrying this interval sends. stac compares
    /// it closed at both ends, so an item stamped exactly at `end_ms` can
    /// come back even though the interval excludes that instant
    pub fn to_stac_datetime(self) -> String {
        format!(
            "{}/{}",
            format_rfc3339(self.start_ms),
            format_rfc3339(self.end_ms)
        )
    }
}

fn parse_ms(s: &str) -> Option<i64> {
    let num = |v: &str| match !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()) {
        true => v.parse::<i64>().ok(),
        false => None,
    };
    let (date, rest) = s.split_at_checked(10)?;
    let mut parts = date.split('-');
    let (y, mo, d) = (
        num(parts.next()?)?,
        num(parts.next()?)?,
        num(parts.next()?)?,
    );
    if parts.next().is_some() {
        return None;
    }
    let rest = rest.strip_prefix(['T', 't'])?;
    let (time, offset_ms) = match rest.strip_suffix(['Z', 'z']) {
        Some(time) => (time, 0),
        None => {
            let (time, offset) = rest.split_at_checked(rest.len().checked_sub(6)?)?;
            let sign = match offset.as_bytes()[0] {
                b'+' => 1,
                b'-' => -1,
                _ => return None,
            };
            let (oh, om) = offset[1..].split_once(':')?;
            (time, sign * (num(oh)? * 3600 + num(om)? * 60) * 1000)
        }
    };
    let mut parts = time.split(':');
    let (h, mi) = (num(parts.next()?)?, num(parts.next()?)?);
    let seconds = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let (sec, frac) = match seconds.split_once('.') {
        None => (num(seconds)?, 0),
        Some((sec, frac)) => {
            if frac.is_empty() || !frac.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            // truncate or pad to milliseconds, the engine's resolution
            let milli: String = frac.chars().chain("000".chars()).take(3).collect();
            (num(sec)?, num(&milli)?)
        }
    };
    if !(1..=12).contains(&mo)
        || !(1..=days_in_month(y, mo)).contains(&d)
        || h > 23
        || mi > 59
        || sec > 60
    {
        return None;
    }
    Some((days_from_civil(y, mo, d) * 86_400 + h * 3600 + mi * 60 + sec) * 1000 + frac - offset_ms)
}

pub(crate) fn days_in_month(y: i64, m: i64) -> i64 {
    let leap = y % 4 == 0 && (y % 100 != 0 || y % 400 == 0);
    match m {
        2 if leap => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// days since 1970-01-01 in the proleptic gregorian calendar, and its
/// inverse. howard hinnant's `days_from_civil` / `civil_from_days`
pub(crate) fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

pub(crate) fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

pub(crate) fn days_since_1970(date: &str) -> Result<i64> {
    const MILLISECONDS_PER_DAY: i64 = 86_400_000;
    let midnight = parse_rfc3339(&format!("{date}T00:00:00Z")).map_err(|_| {
        Error::InvalidGraph(format!(
            "date {date:?} is not YYYY-MM-DD or not a day of the calendar"
        ))
    })?;
    Ok(midnight.div_euclid(MILLISECONDS_PER_DAY))
}

/// how a pull combines the items covering one window. `datetime`, or the
/// pull's own interval where it has one, picks the interval and this
/// picks what the interval collapses to. the composite is fixed at the
/// source either way, only the interval moves per pull
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Composite {
    /// most recent item wins each pixel, older ones fill its nodata
    #[default]
    Latest,
    Mean,
    Median,
    Min,
    Max,
    /// the value at this percent of the sorted stack, 0..=100, linearly
    /// interpolated between the two neighbouring ranks. a percent outside
    /// the range clamps into it
    Percentile(f64),
    /// population standard deviation of the stack
    StdDev,
    /// how many items had a value at the pixel
    Count,
    GapFill {
        longest_gap_days: u32,
        days_band: bool,
    },
}

impl Composite {
    pub fn output_value_kind(self, input: ValueKind) -> Option<ValueKind> {
        match (self, input) {
            (Composite::Count, _) => Some(ValueKind::Continuous),
            (Composite::Latest | Composite::Min | Composite::Max, _) => Some(input),
            (
                Composite::Mean
                | Composite::Median
                | Composite::Percentile(_)
                | Composite::StdDev
                | Composite::GapFill { .. },
                ValueKind::Continuous | ValueKind::Peak,
            ) => Some(input),
            (
                Composite::Mean
                | Composite::Median
                | Composite::Percentile(_)
                | Composite::StdDev
                | Composite::GapFill { .. },
                ValueKind::Categorical,
            ) => None,
        }
    }

    pub fn output_dtype(self, input: Dtype) -> Dtype {
        match self {
            Composite::Latest | Composite::Min | Composite::Max => input,
            Composite::Mean
            | Composite::Median
            | Composite::Percentile(_)
            | Composite::StdDev
            | Composite::Count
            | Composite::GapFill { .. } => Dtype::F64,
        }
    }
}

const DAY_MS: i64 = 86_400_000;

fn utc_date(epoch_ms: i64) -> i64 {
    epoch_ms.div_euclid(DAY_MS)
}

const SHORTEST_GAP_DAYS: u32 = 2;

#[derive(Clone, Debug, PartialEq)]
pub struct ItemMask {
    pub asset: String,
    pub valid_values: Vec<f64>,
}

#[derive(Clone)]
pub struct StacSearch {
    /// stac api root, e.g. `https://earth-search.aws.element84.com/v1`
    pub api: String,
    pub collection: String,
    /// asset keys holding the cogs, e.g. `["data"]`, or `["red", "nir"]`
    /// for a collection with one cog per band. items missing any listed
    /// asset are skipped, pulls concatenate bands in this order
    pub assets: Vec<String>,
    /// lon/lat anchor bbox: min lon, min lat, max lon, max lat. searched
    /// once at open to pick the grid and crs, pulls search past it lazily
    pub bbox: [f64; 4],
    /// rfc 3339 instant or interval, verbatim stac `datetime`
    pub datetime: Option<String>,
    /// items per search page. a search follows `next` links until the api
    /// runs out, so this is page size only, not a coverage limit
    pub limit: u32,
    /// what a pull does with the items covering one window
    pub composite: Composite,
    pub value_kinds: BTreeMap<String, ValueKind>,
    pub item_mask: Option<ItemMask>,
    pub polled: bool,
    pub needs_one_sun_position: bool,
    pub sas_token: Option<SasTokenService>,
}

impl StacSearch {
    pub fn new(api: &str, collection: &str, asset: &str, bbox: [f64; 4]) -> Self {
        StacSearch {
            api: api.into(),
            collection: collection.into(),
            assets: vec![asset.into()],
            bbox,
            datetime: None,
            limit: 100,
            composite: Composite::default(),
            value_kinds: BTreeMap::new(),
            item_mask: None,
            polled: false,
            needs_one_sun_position: false,
            sas_token: None,
        }
    }

    fn item_assets(&self) -> Vec<String> {
        self.assets
            .iter()
            .chain(self.item_mask.iter().map(|mask| &mask.asset))
            .cloned()
            .collect()
    }

    pub fn asset_value_kinds(&self) -> Result<Vec<ValueKind>> {
        if let Some(unknown) = self
            .value_kinds
            .keys()
            .find(|key| !self.assets.contains(*key))
        {
            return Err(Error::Source(format!(
                "value_kind names {unknown}, which is not one of the assets {:?}",
                self.assets
            )));
        }
        self.assets
            .iter()
            .map(|asset| {
                let kind = self
                    .value_kinds
                    .get(asset)
                    .copied()
                    .unwrap_or(ValueKind::Continuous);
                if self.composite.output_value_kind(kind).is_none() {
                    let composite = format!("{:?}", self.composite).to_lowercase();
                    return Err(Error::Source(format!(
                        "the {composite} composite blends values, so the categorical asset \
                         {asset} takes latest, min, max or count"
                    )));
                }
                Ok(kind)
            })
            .collect()
    }

    pub fn searched_time(&self, pull_time: Option<TimeInterval>) -> Result<Option<TimeInterval>> {
        let Composite::GapFill {
            longest_gap_days, ..
        } = self.composite
        else {
            return Ok(pull_time);
        };
        if longest_gap_days < SHORTEST_GAP_DAYS {
            return Err(Error::Source(format!(
                "a gapfill composite needs a longest_gap_days of at least {SHORTEST_GAP_DAYS}, the \
                 days from a clear date before a hole to one after it, not {longest_gap_days}"
            )));
        }
        let date = self.filled_date(pull_time)?;
        // an item this many days off has its partner on the other side at least one day off
        let furthest_days = i64::from(longest_gap_days) - 1;
        let (first, last) = (date - furthest_days, date + furthest_days + 1);
        // rfc 3339 years have four digits
        if first < days_from_civil(0, 1, 1) || last >= days_from_civil(10_000, 1, 1) {
            return Err(Error::Source(format!(
                "longest_gap_days = {longest_gap_days} searches dates outside the years 0 to 9999"
            )));
        }
        Ok(Some(TimeInterval::new(first * DAY_MS, last * DAY_MS)))
    }

    fn filled_date(&self, pull_time: Option<TimeInterval>) -> Result<i64> {
        let time = match (pull_time, &self.datetime) {
            (Some(time), _) => time,
            (None, Some(datetime)) if datetime.contains('/') => TimeInterval::parse(datetime)?,
            (None, Some(datetime)) => {
                let instant = parse_rfc3339(datetime)?;
                TimeInterval::new(instant, instant)
            }
            (None, None) => {
                return Err(Error::Source(
                    "a gapfill composite fills the holes of one date, so its search needs a \
                     datetime"
                        .into(),
                ));
            }
        };
        let date = utc_date(time.start_ms);
        if utc_date((time.end_ms - 1).max(time.start_ms)) != date {
            return Err(Error::SeveralDates { time });
        }
        Ok(date)
    }
}

struct Found {
    /// one href per search asset, in asset order
    hrefs: Vec<String>,
    datetime: String,
    /// lon/lat footprint straight from the stac feature
    bbox: [f64; 4],
    crs: Crs,
    /// band count each asset declares, `None` when it declares none
    bands: Vec<Option<u16>>,
    sun: Option<SunPosition>,
}

struct Item {
    /// one href per search asset, in asset order
    hrefs: Vec<String>,
    datetime: String,
    sun: Option<SunPosition>,
    /// footprint in the anchor crs, for skipping items a pull misses
    bboxes: Vec<Bbox>,
    /// set only when the item's own crs is not the anchor's, in which case
    /// a read warps it onto the anchor grid
    reprojection: Option<Reprojection>,
    /// one reader per asset, opened on first read and shared by every
    /// concurrent read of the item after
    readers: Vec<OnceLock<CogReader<RemoteRange>>>,
}

impl Item {
    fn intersects(&self, window: &Bbox) -> bool {
        self.bboxes.iter().any(|bbox| bbox.intersects(window))
    }
}

/// what reading an item off the anchor crs needs: its own crs, and the
/// anchor-to-item transform that both plans the region to read and
/// inverse-maps the output pixel centers into it
pub(crate) struct Reprojection {
    crs: Crs,
    from_anchor: projicio_core::Transform,
}

impl Reprojection {
    pub(crate) fn new(anchor: &Crs, crs: Crs) -> Result<Reprojection> {
        let from_anchor =
            projicio_core::Transform::new(&anchor.transform_input(), &crs.transform_input())
                .map_err(|e| Error::Projection(e.to_string()))?;
        Ok(Reprojection { crs, from_anchor })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum SearchArea {
    Block(i32, i32),
    Layer,
}

type SearchKey = (SearchArea, Option<TimeInterval>);
type ItemPool = Arc<Mutex<HashMap<String, Weak<Item>>>>;

struct SearchResult {
    items: Vec<Arc<Item>>,
    item_pool: ItemPool,
}

impl SearchResult {
    fn item_keys(&self) -> HashSet<&str> {
        let items = self.items.iter();
        items.map(|item| item.hrefs[0].as_str()).collect()
    }
}

impl Drop for SearchResult {
    fn drop(&mut self) {
        self.items.clear();
        self.item_pool
            .lock()
            .unwrap()
            .retain(|_, item| item.strong_count() > 0);
    }
}

struct CachedSearch {
    result: Arc<SearchResult>,
    last_used: u64,
}

#[derive(Default)]
struct SearchCache {
    entries: HashMap<SearchKey, CachedSearch>,
    match_references: usize,
    tick: u64,
    evicted_areas: HashSet<SearchArea>,
}

impl SearchCache {
    fn get(&mut self, key: &SearchKey) -> Option<Arc<SearchResult>> {
        self.tick += 1;
        let tick = self.tick;
        let entry = self.entries.get_mut(key)?;
        entry.last_used = tick;
        Some(entry.result.clone())
    }

    fn insert(&mut self, key: SearchKey, result: Arc<SearchResult>) -> Arc<SearchResult> {
        if let Some(cached) = self.get(&key) {
            return cached;
        }
        self.tick += 1;
        let last_used = self.tick;
        self.match_references += result.items.len();
        self.entries.insert(
            key,
            CachedSearch {
                result: result.clone(),
                last_used,
            },
        );
        self.evict_over_limits();
        result
    }

    fn replace(&mut self, key: &SearchKey, result: Arc<SearchResult>) {
        let Some(entry) = self.entries.get_mut(key) else {
            return;
        };
        self.match_references += result.items.len();
        self.match_references -= entry.result.items.len();
        entry.result = result;
        self.evict_over_limits();
    }

    fn evict_over_limits(&mut self) {
        while self.entries.len() > MAX_CACHED_SEARCHES
            || self.match_references > MAX_CACHED_SEARCH_MATCHES
        {
            let oldest = self
                .entries
                .iter()
                .map(|(key, entry)| (entry.last_used, *key))
                .min();
            let Some((_, oldest_key)) = oldest else {
                break;
            };
            let removed = self.entries.remove(&oldest_key).unwrap();
            self.match_references -= removed.result.items.len();
            self.evicted_areas.insert(oldest_key.0);
        }
    }
}

struct Inner {
    search: StacSearch,
    client: reqwest::blocking::Client,
    sas_token: Option<Arc<SasToken>>,
    /// the anchor item's crs, which every pull comes back on
    crs: Crs,
    base_resolution: f64,
    asset_bands: Vec<u16>,
    asset_value_kinds: Vec<ValueKind>,
    asset_dtypes: Vec<Dtype>,
    item_dtypes: BandDtypes,
    dtypes: BandDtypes,
    bands: u16,
    /// lon/lat to the anchor crs for item footprints, `None` when it is 4326
    to_native: Option<projicio_core::Transform>,
    /// the anchor crs to lon/lat for pull windows, `None` when it is 4326
    to_lonlat: Option<projicio_core::Transform>,
    // the anchor search bbox in the anchor crs, which sizes a reprojected grid
    extent: Bbox,
    /// the open search is fixed configuration state, capped by
    /// `MAX_SEARCH_ITEMS`, and supplies the anchor readers
    anchor_items: Vec<Arc<Item>>,
    /// live items keyed by href, so blocks and pull times share readers
    item_pool: ItemPool,
    /// completed block searches, keyed by block and pull time
    searches: Mutex<SearchCache>,
    sun: Option<SunPosition>,
}

fn shared_sun_position(items: &[Arc<Item>]) -> Result<SunPosition> {
    let mut shared: Option<(SunPosition, &str)> = None;
    for item in items {
        let href = item.hrefs[0].as_str();
        let sun = item.sun.ok_or_else(|| {
            Error::SunPosition(format!(
                "the stac item of {href} has no view:sun_azimuth and view:sun_elevation, so set sun_zenith and sun_azimuth"
            ))
        })?;
        match shared {
            Some((first, first_href)) if first != sun => {
                return Err(Error::SunPosition(format!(
                    "the stac layer has scenes with different sun angles, {first:?} in {first_href} and {sun:?} in \
                     {href}, and one correction takes one scene, so narrow its datetime and bbox"
                )));
            }
            _ => shared = Some((sun, href)),
        }
    }
    shared
        .map(|(sun, _)| sun)
        .ok_or_else(|| Error::SunPosition("the stac search has no scene".into()))
}

pub struct StacSrc {
    inner: Arc<Inner>,
    origin_x: f64,
    origin_y: f64,
    bands: u16,
    crs: Crs,
    value_kinds: BandKinds,
}

/// one search, following the response's `next` links until the api runs
/// out of pages, so coverage never depends on `limit`
fn search_page(
    client: &reqwest::blocking::Client,
    search: &StacSearch,
    bbox: [f64; 4],
    time: Option<TimeInterval>,
) -> Result<Vec<Found>> {
    let fail = |detail: String| Error::Source(detail);
    let [minx, miny, maxx, maxy] = bbox;
    let mut url = format!(
        "{}/search?collections={}&bbox={minx},{miny},{maxx},{maxy}&limit={}",
        search.api, search.collection, search.limit
    );
    // a pull's interval replaces the search's own for this search
    let datetime = time
        .map(TimeInterval::to_stac_datetime)
        .or_else(|| search.datetime.clone());
    if let Some(dt) = datetime {
        url.push_str(&format!("&datetime={dt}"));
    }

    let item_assets = search.item_assets();
    let mut found = Vec::new();
    let mut seen = 0usize;
    loop {
        let text = client
            .get(&url)
            .header(reqwest::header::ACCEPT, "application/geo+json")
            .send()
            .and_then(|r| r.error_for_status())
            .and_then(|r| r.text())
            .map_err(|e| fail(format!("stac search failed: {e}")))?;
        let body: serde_json::Value = serde_json::from_str(&text)
            .map_err(|e| fail(format!("stac search returned invalid json: {e}")))?;

        let features = body["features"]
            .as_array()
            .ok_or_else(|| fail("stac search response has no features".into()))?;
        seen += features.len();
        if seen > MAX_SEARCH_ITEMS {
            let advice = match (search.composite, time) {
                (
                    Composite::GapFill {
                        longest_gap_days, ..
                    },
                    Some(time),
                ) => format!(
                    "longest_gap_days = {longest_gap_days} searches {} days, so make it or the layer's bbox smaller",
                    (time.end_ms - time.start_ms) / DAY_MS
                ),
                _ => "narrow the search".into(),
            };
            return Err(fail(format!(
                "stac search over bbox {minx},{miny},{maxx},{maxy} passed {MAX_SEARCH_ITEMS} items across its pages, {advice}"
            )));
        }
        for f in features {
            if let Some(item) = parse_found(f, &item_assets)? {
                found.push(item);
            }
        }

        let next = body["links"].as_array().and_then(|links| {
            links
                .iter()
                .find(|l| l["rel"].as_str() == Some("next"))
                .and_then(|l| l["href"].as_str())
        });
        match next {
            Some(href) => url = href.to_string(),
            None => break,
        }
    }
    Ok(found)
}

fn asset_crs_text(asset: &serde_json::Value, properties: &serde_json::Value) -> Option<String> {
    // stac projection fields on an asset override the item properties, a null on the asset included
    let field = move |name: &str| {
        asset
            .get(name)
            .or_else(|| properties.get(name))
            .filter(|value| !value.is_null())
    };
    // gdal's json_object_get_string gives a number's digits and an object's json text
    let text = |value: &serde_json::Value| match value {
        serde_json::Value::String(text) => text.clone(),
        other => other.to_string(),
    };
    // gdal's stacit ParseAsset takes the first of proj:code, proj:epsg, proj:wkt2 and proj:projjson
    if let Some(code) = field("proj:code") {
        return Some(text(code));
    }
    if let Some(epsg) = field("proj:epsg") {
        return Some(format!("EPSG:{}", text(epsg)));
    }
    if let Some(wkt2) = field("proj:wkt2").and_then(|value| value.as_str()) {
        return Some(wkt2.to_string());
    }
    field("proj:projjson")
        .filter(|value| value.is_object())
        .map(text)
}

fn item_crs(f: &serde_json::Value, assets: &[String]) -> Result<Option<Crs>> {
    let item = &f["id"];
    // gdal's stacit ParseAsset skips an asset with no crs field, so the item loses that asset
    let Some(texts) = assets
        .iter()
        .map(|asset| {
            asset_crs_text(&f["assets"][asset], &f["properties"]).map(|text| (asset, text))
        })
        .collect::<Option<Vec<_>>>()
    else {
        return Ok(None);
    };
    let (first_asset, first_text) = &texts[0];
    if let Some((asset, _)) = texts.iter().find(|(_, text)| text != first_text) {
        return Err(Error::Source(format!(
            "stac item {item} gives asset {first_asset} and asset {asset} different crs, \
             every asset of an item is read on one crs"
        )));
    }
    Crs::parse(first_text)
        .map(Some)
        .map_err(|e| Error::Source(format!("stac item {item} asset {first_asset}: {e}")))
}

fn parse_found(f: &serde_json::Value, assets: &[String]) -> Result<Option<Found>> {
    // every asset or none: a partial item cannot serve a full band stack
    let Some(hrefs) = assets
        .iter()
        .map(|a| f["assets"][a]["href"].as_str().map(str::to_string))
        .collect::<Option<Vec<String>>>()
    else {
        return Ok(None);
    };
    // stac allows a null datetime on an item with a start_datetime and an end_datetime
    let Some(datetime) = ["datetime", "end_datetime", "start_datetime"]
        .iter()
        .find_map(|name| f["properties"][name].as_str())
        .map(str::to_string)
    else {
        return Ok(None);
    };
    let bbox: Vec<f64> = f["bbox"]
        .as_array()
        .map(|a| a.iter().filter_map(|v| v.as_f64()).collect())
        .unwrap_or_default();
    let bbox = match bbox[..] {
        [west, south, east, north] => [west, south, east, north],
        // geojson bboxes with heights have the lowest height third and the highest last
        [west, south, _, east, north, _] => [west, south, east, north],
        _ => return Ok(None),
    };
    let Some(crs) = item_crs(f, assets)? else {
        return Ok(None);
    };
    // raster:bands is the per-asset one, eo:bands the spectral list, both
    // one entry per band. an asset declaring neither is not filtered
    let bands = assets
        .iter()
        .map(|a| {
            ["raster:bands", "eo:bands"]
                .iter()
                .find_map(|k| f["assets"][a][k].as_array())
                .and_then(|arr| u16::try_from(arr.len()).ok())
        })
        .collect();
    let degrees = |name: &str| f["properties"][name].as_f64();
    let sun = degrees("view:sun_elevation")
        .zip(degrees("view:sun_azimuth"))
        .map(|(elevation, azimuth)| SunPosition {
            zenith_degrees: 90.0 - elevation,
            azimuth_degrees: azimuth,
        });
    Ok(Some(Found {
        sun,
        hrefs,
        datetime,
        bbox,
        crs,
        bands,
    }))
}

fn open_asset(
    asset: &str,
    href: &str,
    sas_token: Option<&Arc<SasToken>>,
) -> Result<CogReader<RemoteRange>> {
    let in_asset = |e: Error| Error::Source(format!("stac item asset {asset} at {href}: {e}"));
    let range = RemoteRange::with_token(href, sas_token.cloned()).map_err(in_asset)?;
    let reader = CogReader::open(range).map_err(|e| in_asset(e.into()))?;
    pixel_grid(&reader).map_err(in_asset)?;
    Ok(reader)
}

impl StacSrc {
    /// searches the anchor bbox and opens the most recent item's cogs to
    /// anchor the grid. blocking http, call it off the async runtime
    pub fn open(search: &StacSearch) -> Result<StacSrc> {
        if search.assets.is_empty() {
            return Err(Error::Source("stac search names no assets".into()));
        }
        let asset_value_kinds = search.asset_value_kinds()?;
        let client = reqwest::blocking::Client::new();
        let mut found = search_page(&client, search, search.bbox, search.searched_time(None)?)?;
        if found.is_empty() {
            return Err(Error::Source(format!(
                "stac search matched no items with assets {:?}",
                search.item_assets()
            )));
        }
        // most recent first, so it anchors crs and grid
        found.sort_by(|a, b| b.datetime.cmp(&a.datetime));
        let crs = found[0].crs.clone();
        let anchor_key = found[0].hrefs[0].clone();

        let (to_native, to_lonlat) = if crs == Crs::wgs84() {
            (None, None)
        } else {
            let auth = crs.transform_input();
            let proj = |from: &str, to: &str| {
                projicio_core::Transform::new(from, to)
                    .map_err(|e| Error::Projection(e.to_string()))
            };
            (
                Some(proj("EPSG:4326", &auth)?),
                Some(proj(&auth, "EPSG:4326")?),
            )
        };

        let sas_token = search.sas_token.clone().map(SasToken::new).map(Arc::new);
        // the anchor cogs open before the filter runs, their band counts
        // are what the other items are held to
        let readers = search
            .item_assets()
            .iter()
            .zip(&found[0].hrefs)
            .map(|(asset, href)| open_asset(asset, href, sas_token.as_ref()))
            .collect::<Result<Vec<_>>>()?;
        let output_assets = search.assets.len();
        let finest = readers[..output_assets]
            .iter()
            .map(|reader| reader.meta())
            .collect::<std::result::Result<Vec<_>, _>>()?
            .into_iter()
            .min_by(|a, b| a.pixel_width.total_cmp(&b.pixel_width))
            .cloned()
            .expect("a search names at least one asset");
        let asset_bands = readers
            .iter()
            .map(band_count)
            .collect::<Result<Vec<u16>>>()?;
        if let Some(mask) = &search.item_mask
            && asset_bands[output_assets] != 1
        {
            return Err(Error::Source(format!(
                "item_mask asset {} has {} bands, a mask reads one",
                mask.asset, asset_bands[output_assets]
            )));
        }
        let asset_dtypes = readers
            .iter()
            .map(|reader| cog_dtype(reader, None))
            .collect::<Result<Vec<Dtype>>>()?;
        if let Some((asset, dtype)) = search
            .assets
            .iter()
            .zip(&asset_dtypes)
            .find(|(_, dtype)| !dtype.marks_absent_cells())
        {
            return Err(Error::Source(format!(
                "stac asset {asset} is {dtype:?}, an integer with no nodata, so pixels outside an \
                 item read as 0 and hide every older item"
            )));
        }
        let band_dtypes: Vec<Dtype> = asset_dtypes[..output_assets]
            .iter()
            .zip(&asset_bands[..output_assets])
            .flat_map(|(dtype, asset_band_count)| {
                std::iter::repeat_n(*dtype, usize::from(*asset_band_count))
            })
            .collect();
        let days_to_nearest_clear = matches!(
            search.composite,
            Composite::GapFill {
                days_band: true,
                ..
            }
        );
        let dtypes = BandDtypes::from_bands(
            band_dtypes
                .iter()
                .map(|dtype| search.composite.output_dtype(*dtype))
                .chain(days_to_nearest_clear.then_some(Dtype::F64))
                .collect(),
        );
        let item_dtypes = BandDtypes::from_bands(band_dtypes);
        let bands = asset_bands[..output_assets].iter().sum();
        let value_kinds = BandKinds::from_bands(
            asset_value_kinds
                .iter()
                .zip(&asset_bands[..output_assets])
                .flat_map(|(kind, asset_band_count)| {
                    let served = search
                        .composite
                        .output_value_kind(*kind)
                        .expect("asset_value_kinds refuses a composite that blends an asset");
                    std::iter::repeat_n(served, usize::from(*asset_band_count))
                })
                .chain(days_to_nearest_clear.then_some(ValueKind::Continuous))
                .collect(),
        );

        let extent = native_bboxes(to_native.as_ref(), &search.bbox)?
            .into_iter()
            .reduce(|a, b| a.union(&b))
            .expect("a bbox has at least one part");
        let item_pool = Arc::new(Mutex::new(HashMap::new()));
        let mut inner = Inner {
            search: search.clone(),
            client,
            sas_token,
            crs: crs.clone(),
            base_resolution: finest.pixel_width,
            asset_bands,
            asset_dtypes,
            item_dtypes,
            dtypes,
            asset_value_kinds: asset_value_kinds
                .into_iter()
                .chain(search.item_mask.iter().map(|_| ValueKind::Categorical))
                .collect(),
            bands,
            to_native,
            to_lonlat,
            extent,
            anchor_items: Vec::new(),
            item_pool,
            searches: Mutex::new(SearchCache::default()),
            sun: None,
        };
        inner.anchor_items = inner.intern(found)?;
        if search.needs_one_sun_position {
            inner.sun = Some(shared_sun_position(&inner.anchor_items)?);
        }
        let anchor = inner
            .anchor_items
            .iter()
            .find(|item| item.hrefs[0] == anchor_key)
            .cloned()
            .ok_or_else(|| {
                Error::Source(format!(
                    "anchor item {anchor_key} declares a band count its cogs do not have"
                ))
            })?;
        for (slot, reader) in anchor.readers.iter().zip(readers) {
            assert!(
                slot.set(reader).is_ok(),
                "a fresh anchor item has no readers yet"
            );
        }
        Ok(StacSrc {
            inner: Arc::new(inner),
            origin_x: finest.origin_x,
            origin_y: finest.origin_y,
            bands: bands + u16::from(days_to_nearest_clear),
            crs,
            value_kinds,
        })
    }

    /// live items retained by the open search, cached blocks or active pulls
    pub fn item_count(&self) -> usize {
        let mut items = self.inner.item_pool.lock().unwrap();
        items.retain(|_, item| item.strong_count() > 0);
        items.len()
    }

    /// the crs every pull comes back on, from the most recent anchor item
    pub fn crs(&self) -> &Crs {
        &self.crs
    }

    /// the anchor item's cog bands summed across the search's assets, plus
    /// the days band of a gap fill
    pub fn bands(&self) -> u16 {
        self.bands
    }
}

fn native_bbox(to_native: Option<&projicio_core::Transform>, b: &[f64; 4]) -> Result<Bbox> {
    match to_native {
        None => Ok(Bbox::new(b[0], b[1], b[2], b[3])),
        Some(t) => {
            let edges = densified_edges(b[0], b[1], b[2], b[3]);
            let converted = t
                .convert_batch(&edges)
                .map_err(|e| Error::Source(e.to_string()))?;
            let mut min = (f64::INFINITY, f64::INFINITY);
            let mut max = (f64::NEG_INFINITY, f64::NEG_INFINITY);
            for Coord3d { x, y, .. } in converted {
                min = (min.0.min(x), min.1.min(y));
                max = (max.0.max(x), max.1.max(y));
            }
            Ok(Bbox::new(min.0, min.1, max.0, max.1))
        }
    }
}

fn native_bboxes(
    to_native: Option<&projicio_core::Transform>,
    bbox: &[f64; 4],
) -> Result<Vec<Bbox>> {
    let [west, south, east, north] = *bbox;
    // geojson bboxes across 180 degrees have a west greater than their east
    match west > east {
        true => Ok(vec![
            native_bbox(to_native, &[west, south, 180.0, north])?,
            native_bbox(to_native, &[-180.0, south, east, north])?,
        ]),
        false => Ok(vec![native_bbox(to_native, bbox)?]),
    }
}

fn block_bbox(ix: i32, iy: i32) -> [f64; 4] {
    [
        (f64::from(ix) * BLOCK_DEG).max(-180.0),
        (f64::from(iy) * BLOCK_DEG).max(-90.0),
        (f64::from(ix + 1) * BLOCK_DEG).min(180.0),
        (f64::from(iy + 1) * BLOCK_DEG).min(90.0),
    ]
}

impl Inner {
    fn lonlat_bboxes(&self, b: &Bbox) -> Result<Vec<[f64; 4]>> {
        match &self.to_lonlat {
            None => Ok(vec![[b.min_x, b.min_y, b.max_x, b.max_y]]),
            Some(t) => {
                let edges = densified_edges(b.min_x, b.min_y, b.max_x, b.max_y);
                let converted = t
                    .convert_batch(&edges)
                    .map_err(|e| Error::Source(e.to_string()))?;
                let points = converted.iter().map(|point| (point.x, point.y)).collect();
                let envelope = |side: Vec<(f64, f64)>| {
                    side.into_iter().fold(
                        [
                            f64::INFINITY,
                            f64::INFINITY,
                            f64::NEG_INFINITY,
                            f64::NEG_INFINITY,
                        ],
                        |[west, south, east, north], (lon, lat)| {
                            [west.min(lon), south.min(lat), east.max(lon), north.max(lat)]
                        },
                    )
                };
                Ok(split_at_antimeridian(points)
                    .into_iter()
                    .map(envelope)
                    .collect())
            }
        }
    }

    /// keep items matching the anchor's per-asset band counts, sharing
    /// live items by their first asset's href
    fn intern(&self, found: Vec<Found>) -> Result<Vec<Arc<Item>>> {
        let mut candidates = Vec::new();
        let mut seen = HashSet::new();
        for f in found {
            if f.bands
                .iter()
                .zip(&self.asset_bands)
                .any(|(declared, anchor)| declared.is_some_and(|b| b != *anchor))
            {
                continue;
            }
            let key = f.hrefs[0].clone();
            if !seen.insert(key.clone()) {
                continue;
            }
            if let Some(item) = self
                .item_pool
                .lock()
                .unwrap()
                .get(&key)
                .and_then(Weak::upgrade)
            {
                candidates.push((key, item));
                continue;
            }
            let reprojection = match f.crs == self.crs {
                true => None,
                false => Some(Reprojection::new(&self.crs, f.crs)?),
            };
            let candidate = Arc::new(Item {
                bboxes: native_bboxes(self.to_native.as_ref(), &f.bbox)?,
                readers: f.hrefs.iter().map(|_| OnceLock::new()).collect(),
                hrefs: f.hrefs,
                datetime: f.datetime,
                sun: f.sun,
                reprojection,
            });
            candidates.push((key, candidate));
        }
        let mut pool = self.item_pool.lock().unwrap();
        Ok(candidates
            .into_iter()
            .map(
                |(key, candidate)| match pool.get(&key).and_then(Weak::upgrade) {
                    Some(item) => item,
                    None => {
                        pool.insert(key, Arc::downgrade(&candidate));
                        candidate
                    }
                },
            )
            .collect())
    }

    fn search_area(&self, key: SearchKey) -> Result<Arc<SearchResult>> {
        if let Some(result) = self.searches.lock().unwrap().get(&key) {
            return Ok(result);
        }
        let result = self.request_area(key)?;
        Ok(self.searches.lock().unwrap().insert(key, result))
    }

    fn request_area(&self, (area, time): SearchKey) -> Result<Arc<SearchResult>> {
        let bboxes = match area {
            SearchArea::Block(ix, iy) => vec![block_bbox(ix, iy)],
            SearchArea::Layer => self.lonlat_bboxes(&self.extent)?,
        };
        let mut found = Vec::new();
        for bbox in bboxes {
            found.extend(search_page(&self.client, &self.search, bbox, time)?);
        }
        Ok(Arc::new(SearchResult {
            items: self.intern(found)?,
            item_pool: self.item_pool.clone(),
        }))
    }

    fn repeat_searches(&self) -> Result<Option<Bbox>> {
        let earlier: Vec<(SearchKey, Arc<SearchResult>)> = {
            let searches = self.searches.lock().unwrap();
            let entries = searches.entries.iter();
            entries
                .map(|(key, entry)| (*key, entry.result.clone()))
                .collect()
        };
        let mut changed = Vec::new();
        for (key, earlier) in earlier {
            let found = self.request_area(key)?;
            if found.item_keys() != earlier.item_keys() {
                changed.push((key, found));
            }
        }
        let mut searches = self.searches.lock().unwrap();
        // engines keep serving chunks of an evicted search, which no later poll repeats
        let mut changed_areas = searches.evicted_areas.clone();
        changed_areas.extend(changed.iter().map(|((area, _), _)| *area));
        let stale_areas = changed_areas
            .into_iter()
            .map(|area| match area {
                SearchArea::Block(ix, iy) => {
                    native_bbox(self.to_native.as_ref(), &block_bbox(ix, iy))
                }
                SearchArea::Layer => Ok(self.extent),
            })
            .collect::<Result<Vec<Bbox>>>()?;
        searches.evicted_areas.clear();
        for (key, found) in changed {
            searches.replace(&key, found);
        }
        Ok(stale_areas.into_iter().reduce(|a, b| a.union(&b)))
    }

    /// return every cached or freshly searched block the window touches
    fn search_results(
        &self,
        windows: &[[f64; 4]],
        time: Option<TimeInterval>,
    ) -> Result<Vec<Arc<SearchResult>>> {
        let block = |v: f64, limit: f64| {
            (v.clamp(-limit, limit) / BLOCK_DEG)
                .floor()
                .min(limit / BLOCK_DEG - 1.0) as i32
        };
        let mut results = Vec::new();
        let mut missing = Vec::new();
        {
            let mut searches = self.searches.lock().unwrap();
            for [west, south, east, north] in windows {
                for iy in block(*south, 90.0)..=block(*north, 90.0) {
                    for ix in block(*west, 180.0)..=block(*east, 180.0) {
                        let key = (SearchArea::Block(ix, iy), time);
                        match searches.get(&key) {
                            Some(result) => results.push(result),
                            None => missing.push(key),
                        }
                    }
                }
            }
        }
        if missing.len() > MAX_BLOCK_SEARCHES {
            return Err(Error::Source(format!(
                "window needs {} cold stac block searches, the cap is {MAX_BLOCK_SEARCHES}",
                missing.len()
            )));
        }
        for key in missing {
            results.push(self.search_area(key)?);
        }
        Ok(results)
    }

    /// one asset's window of an item, its cog opening on first use. an
    /// asset of an item on another crs comes back warped onto the anchor
    /// grid, so it is on the window the caller asked for either way
    fn read_asset(
        &self,
        item: &Item,
        k: usize,
        req: &WindowReq,
        scale_window: &Bbox,
    ) -> Result<RasterChunk> {
        let slot = &item.readers[k];
        let reader = match slot.get() {
            Some(reader) => reader,
            None => {
                let opened = open_asset(
                    &self.search.item_assets()[k],
                    &item.hrefs[k],
                    self.sas_token.as_ref(),
                )?;
                // a concurrent read may have opened the asset first, its reader wins
                slot.get_or_init(|| opened)
            }
        };
        let meta = reader.meta()?.clone();
        let asset_bands = band_count(reader)?;
        if asset_bands != self.asset_bands[k] {
            return Err(Error::Source(format!(
                "stac item asset {} has {asset_bands} bands, the anchor item has {}",
                item.hrefs[k], self.asset_bands[k]
            )));
        }
        let dtype = cog_dtype(reader, None)?;
        if dtype != self.asset_dtypes[k] {
            return Err(Error::Source(format!(
                "stac item asset {} is {dtype:?}, the anchor item's is {:?}",
                item.hrefs[k], self.asset_dtypes[k]
            )));
        }
        let value_kinds = BandKinds::from(self.asset_value_kinds[k]);
        match &item.reprojection {
            None if meta.pixel_width > self.base_resolution
                || !on_asset_grid(reader, &meta, req) =>
            {
                read_resampled(reader, req, self.crs.clone(), &value_kinds)
            }
            None => read_chunk(
                reader,
                req,
                CogGrid::in_crs_units(meta.origin_x, meta.origin_y),
                self.crs.clone(),
                &value_kinds,
                CogRead::Typed(None),
            ),
            Some(reprojection) => read_warped(
                reader,
                req,
                reprojection,
                &self.crs,
                scale_window,
                &value_kinds,
            ),
        }
    }

    fn empty(&self, req: &WindowReq, dtypes: &BandDtypes) -> Result<RasterChunk> {
        let cols = (req.bbox.width() / req.resolution).round() as usize;
        let rows = (req.bbox.height() / req.resolution).round() as usize;
        let bands = (0..usize::from(self.bands))
            .map(|bi| absent_band(dtypes.band(bi), cols, rows, req.resolution))
            .collect();
        Ok(RasterChunk {
            bands: RasterBands::new(bands)?,
            bbox: req.bbox,
            resolution: req.resolution,
            crs: self.crs.clone(),
        })
    }

    /// search coverage for the window at the pull's time, then collect
    /// the matching items once across every touched block
    fn intersecting_items(&self, req: &WindowReq) -> Result<Vec<Arc<Item>>> {
        let results = match self.search.composite {
            // a chunk of a small layer lies in a whole block of scenes the layer does not touch
            Composite::GapFill { .. } => vec![self.search_area((SearchArea::Layer, req.time))?],
            _ => self.search_results(&self.lonlat_bboxes(&req.bbox)?, req.time)?,
        };
        let mut seen = HashSet::new();
        let mut items = Vec::new();
        for result in results {
            for item in &result.items {
                if item.intersects(&req.bbox) && seen.insert(item.hrefs[0].clone()) {
                    items.push(item.clone());
                }
            }
        }
        items.sort_by(|a, b| b.datetime.cmp(&a.datetime));
        if let Some(sun) = self.sun
            && let Some(other) = items.iter().find(|item| item.sun != Some(sun))
        {
            return Err(Error::SunPosition(format!(
                "the layer takes the sun's angles from its scene, {sun:?}, and the window or time asked for has {} \
                 with {:?}",
                other.hrefs[0], other.sun
            )));
        }
        Ok(items)
    }
}

pub(crate) fn on_asset_grid<R: RangeRead>(
    reader: &CogReader<R>,
    meta: &GeoTiffMetadata,
    req: &WindowReq,
) -> bool {
    let (origin_x, origin_y) = (meta.origin_x, meta.origin_y);
    // read_chunk rounds the window's top left corner onto the pixel grid of the level it reads
    let level_resolution = reader.levels()[reader.select_level(req.resolution)].pixel_width;
    let aligned = align_outward(&req.bbox, origin_x, origin_y, level_resolution);
    let tolerance = 1e-6 * level_resolution;
    (aligned.min_x - req.bbox.min_x).abs() <= tolerance
        && (aligned.max_y - req.bbox.max_y).abs() <= tolerance
}

pub(crate) fn read_resampled<R: RangeRead>(
    reader: &CogReader<R>,
    req: &WindowReq,
    crs: Crs,
    value_kinds: &BandKinds,
) -> Result<RasterChunk> {
    let meta = reader.meta()?;
    let origin = (meta.origin_x, meta.origin_y);
    let level_resolution = reader.levels()[reader.select_level(req.resolution)].pixel_width;
    resampled_from_grid(req, origin, level_resolution, value_kinds, |source| {
        let grid = CogGrid::in_crs_units(origin.0, origin.1);
        read_chunk(reader, source, grid, crs, value_kinds, CogRead::Typed(None))
    })
}

/// one asset of an item whose crs is not the anchor's: read the region
/// covering the output window on the item's own pixel grid, then warp it
/// onto the window. the read has to sit on the item grid, `read_chunk`
/// rounds the window onto it and the warp samples what comes back, so an
/// off-grid window would misregister by up to half a pixel
pub(crate) fn read_warped<R: RangeRead>(
    reader: &CogReader<R>,
    req: &WindowReq,
    reprojection: &Reprojection,
    anchor: &Crs,
    scale_window: &Bbox,
    value_kinds: &BandKinds,
) -> Result<RasterChunk> {
    let meta = reader.meta()?;
    let (origin_x, origin_y) = (meta.origin_x, meta.origin_y);
    let (region, _) = inverse_window(&reprojection.from_anchor, &req.bbox, req.resolution, 2.0)?;
    // the source resolution comes from the whole pull window, so a strip of
    // a chunked read picks the overview the whole window picks and two
    // strips cannot land on different ones
    let wanted = local_scale(
        &reprojection.from_anchor,
        (scale_window.min_x + scale_window.max_x) / 2.0,
        (scale_window.min_y + scale_window.max_y) / 2.0,
        req.resolution,
    )?;
    let level = reader.select_level(wanted);
    let resolution = reader.levels()[level].pixel_width;
    // widened at the resolution actually read, so an output pixel at the
    // window edge keeps a full bilinear neighbourhood and two adjoining
    // windows agree on it
    let region = align_outward(
        &region.expand(2.0 * resolution),
        origin_x,
        origin_y,
        resolution,
    );
    let source = req.with_window(region, resolution);
    let chunk = read_chunk(
        reader,
        &source,
        CogGrid::in_crs_units(origin_x, origin_y),
        reprojection.crs.clone(),
        value_kinds,
        CogRead::Typed(None),
    )?;
    warp_to_grid(&chunk, req, &reprojection.from_anchor, anchor, value_kinds)
}

/// one item's window across every asset, the assets read in parallel and
/// their bands concatenated in asset order
async fn read_item(
    inner: &Arc<Inner>,
    item: &Arc<Item>,
    req: &WindowReq,
    scale_window: &Bbox,
) -> Result<RasterChunk> {
    // the pull filters items against the whole window, a strip of it can
    // still miss one, and opening its cogs to find that out costs a fetch
    if !item.intersects(&req.bbox) {
        let (inner, req) = (inner.clone(), *req);
        return crate::engine::offload(move || inner.empty(&req, &inner.item_dtypes)).await;
    }
    let reads = (0..item.readers.len()).map(|k| {
        let inner = inner.clone();
        let item = item.clone();
        let req = *req;
        let scale_window = *scale_window;
        async move {
            let _permit = ASSET_READ_PERMITS
                .acquire()
                .await
                .expect("semaphore is never closed");
            crate::engine::offload(move || inner.read_asset(&item, k, &req, &scale_window)).await
        }
    });
    let mut chunks = futures::future::try_join_all(reads).await?;
    let bands: Vec<terrano_core::TypedBand> = match inner.search.item_mask.clone() {
        None => chunks
            .into_iter()
            .flat_map(|chunk| chunk.bands.into_bands())
            .collect(),
        Some(item_mask) => {
            let resolution = req.resolution;
            crate::engine::offload(move || {
                let quality = chunks.pop().expect("the item mask asset is read last");
                let bands: Vec<_> = chunks
                    .into_iter()
                    .flat_map(|chunk| chunk.bands.into_bands())
                    .collect();
                mask_by_quality(
                    &bands,
                    quality
                        .bands
                        .band(0)
                        .expect("open checks the mask has one band"),
                    &item_mask.valid_values,
                    resolution,
                )
            })
            .await?
        }
    };
    Ok(RasterChunk {
        bands: RasterBands::new(bands)?,
        bbox: req.bbox,
        resolution: req.resolution,
        crs: inner.crs.clone(),
    })
}

/// one window read per item, results in item order. `scale_window` is
/// the whole pull window, which `req` is a strip of when a reduction
/// reads the pull in strips
async fn read_items(
    inner: &Arc<Inner>,
    items: &[Arc<Item>],
    req: &WindowReq,
    scale_window: &Bbox,
) -> Result<Vec<RasterChunk>> {
    let reads = items
        .iter()
        .map(|item| read_item(inner, item, req, scale_window));
    futures::future::try_join_all(reads).await
}

/// most-recent-first fill: each chunk patches the nodata the newer ones
/// left
fn fill_latest(
    mut merged: Option<RasterChunk>,
    chunks: Vec<RasterChunk>,
) -> Result<Option<RasterChunk>> {
    for chunk in chunks {
        match &mut merged {
            None => merged = Some(chunk),
            Some(out) => {
                let (cols, rows) = (out.width(), out.height());
                let filled = out
                    .bands
                    .bands()
                    .iter()
                    .zip(chunk.bands.bands())
                    .map(|(newer, older)| {
                        gathered(&[newer, older], cols, rows, newer.cell_size(), |index| {
                            Some((usize::from(newer.is_absent(index)), index))
                        })
                    })
                    .collect::<Result<Vec<_>>>()?;
                out.bands = RasterBands::new(filled)?;
            }
        }
    }
    Ok(merged)
}

/// a pixel is complete only when every band has a value there
fn complete(chunk: &RasterChunk) -> bool {
    let cells = chunk.width() * chunk.height();
    !chunk
        .bands
        .bands()
        .iter()
        .any(|band| (0..cells).any(|index| band.is_absent(index)))
}

/// the fill walks in waves so the early exit survives parallel reads: it
/// stops after the first complete wave, wasting at most one wave of reads
async fn latest_window(
    inner: &Arc<Inner>,
    items: &[Arc<Item>],
    req: &WindowReq,
) -> Result<Option<RasterChunk>> {
    let mut merged: Option<RasterChunk> = None;
    for wave in items.chunks(MAX_PARALLEL_ITEM_READS) {
        let chunks = read_items(inner, wave, req, &req.bbox).await?;
        merged = crate::engine::offload(move || fill_latest(merged, chunks)).await?;
        if merged.as_ref().is_some_and(complete) {
            break;
        }
    }
    Ok(merged)
}

/// every chunk reduced per pixel per band, one chunk per item. these
/// reducers need every value at a pixel at once, so the caller reads the
/// stack over one strip of the window first and holds it here
fn reduce_chunks(
    chunks: &[RasterChunk],
    req: &WindowReq,
    bands: u16,
    crs: Crs,
    op: Composite,
) -> Result<RasterChunk> {
    let (cols, rows) = (chunks[0].width(), chunks[0].height());
    let mut planes = Vec::with_capacity(usize::from(bands));
    for bi in 0..usize::from(bands) {
        let widened: Vec<_> = chunks
            .iter()
            .map(|c| c.bands.band(bi).expect("equal band counts").to_raster())
            .collect::<core::result::Result<_, _>>()?;
        let stack: Vec<&[f64]> = widened.iter().map(|raster| raster.data()).collect();
        let mut values = Vec::with_capacity(stack.len());
        let mut data = Vec::with_capacity(cols * rows);
        for p in 0..cols * rows {
            values.clear();
            values.extend(stack.iter().map(|pl| pl[p]).filter(|v| v.is_finite()));
            data.push(reduce_values(&mut values, op));
        }
        planes.push(
            terrano_core::Raster::from_vec(cols, rows, data, req.resolution, f64::NAN)
                .map_err(Error::Terrano)?,
        );
    }
    Ok(RasterChunk {
        bands: RasterBands::from_rasters(planes)?,
        bbox: req.bbox,
        resolution: req.resolution,
        crs,
    })
}

/// values one reduction holds at once: every item's value at every pixel
/// of one strip, eight bytes each, so a pull peaks around 32 mb of stack
/// however deep the collection is and a materialize can still have several
/// pulls in flight
pub const STACK_VALUE_BUDGET: usize = 4 << 20;

/// rows of the window one strip covers: the budget over what a row of the
/// stack costs, at least one row and never more than the window has
fn rows_per_strip(cols: usize, rows: usize, bands: u16, depth: usize) -> usize {
    let row_values = cols.max(1) * usize::from(bands).max(1) * depth.max(1);
    (STACK_VALUE_BUDGET / row_values).clamp(1, rows.max(1))
}

/// the window cut into strips of at most `strip_rows` rows, each on the
/// window's own pixel grid so a strip read lands on exactly the pixels the
/// whole window would. one strip when the stack fits the budget
fn row_strips(req: &WindowReq, rows: usize, strip_rows: usize) -> Vec<WindowReq> {
    (0..rows.max(1))
        .step_by(strip_rows)
        .map(|from| {
            let to = (from + strip_rows).min(rows);
            let bbox = Bbox {
                max_y: req.bbox.max_y - from as f64 * req.resolution,
                // the last strip keeps the window's own edge rather than a
                // recomputed one
                min_y: if to >= rows {
                    req.bbox.min_y
                } else {
                    req.bbox.max_y - to as f64 * req.resolution
                },
                ..req.bbox
            };
            req.with_window(bbox, req.resolution)
        })
        .collect()
}

/// the strips' results laid back into the window they were cut from, in
/// row order
fn join_strips(
    parts: Vec<RasterChunk>,
    req: &WindowReq,
    bands: u16,
    crs: Crs,
) -> Result<RasterChunk> {
    let cols = parts[0].width();
    let part_rows: Vec<(usize, usize)> = parts
        .iter()
        .enumerate()
        .flat_map(|(k, part)| (0..part.height()).map(move |row| (k, row)))
        .collect();
    let rows = part_rows.len();
    let planes = (0..usize::from(bands))
        .map(|bi| {
            let strips: Vec<_> = parts
                .iter()
                .map(|part| part.bands.band(bi).expect("equal band counts"))
                .collect();
            gathered(&strips, cols, rows, req.resolution, |index| {
                let (k, row) = part_rows[index / cols];
                Some((k, row * cols + index % cols))
            })
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(RasterChunk {
        bands: RasterBands::new(planes)?,
        bbox: req.bbox,
        resolution: req.resolution,
        crs,
    })
}

/// the items whose footprint reaches a window, by the test the pull uses
/// against the whole window, so a strip and the pull agree on an item
fn items_intersecting(items: &[Arc<Item>], bbox: &Bbox) -> Vec<Arc<Item>> {
    items
        .iter()
        .filter(|item| item.intersects(bbox))
        .cloned()
        .collect()
}

/// the stack path bounded spatially: the window is read and reduced strip
/// by strip, so the stack resident at once is the budget rather than every
/// item's whole window. strips run one after another, each reading the
/// items its own rows touch in parallel the way a whole window did, and an
/// item the strip misses only ever contributed nodata to those rows
async fn reduce_window(
    inner: &Arc<Inner>,
    items: &[Arc<Item>],
    req: &WindowReq,
    op: Composite,
) -> Result<Option<RasterChunk>> {
    if items.is_empty() {
        return Ok(None);
    }
    let cols = (req.bbox.width() / req.resolution).round() as usize;
    let rows = (req.bbox.height() / req.resolution).round() as usize;
    let strip_rows = rows_per_strip(cols, rows, inner.bands, items.len());
    let bands = inner.bands;
    let mut parts = Vec::new();
    for strip in row_strips(req, rows, strip_rows) {
        let over_strip = items_intersecting(items, &strip.bbox);
        if over_strip.is_empty() {
            parts.push(inner.empty(&strip, &inner.dtypes)?);
            continue;
        }
        let chunks = read_items(inner, &over_strip, &strip, &req.bbox).await?;
        let crs = inner.crs.clone();
        parts.push(
            crate::engine::offload(move || reduce_chunks(&chunks, &strip, bands, crs, op)).await?,
        );
    }
    if parts.len() == 1 {
        return Ok(parts.pop());
    }
    let (req, crs) = (*req, inner.crs.clone());
    crate::engine::offload(move || join_strips(parts, &req, bands, crs).map(Some)).await
}

/// the reducers whose answer folds item by item, so a window holds one
/// wave of item chunks however deep the stack. the rest need every value
/// at a pixel at once and go through `reduce_chunks`
#[derive(Clone, Copy)]
enum FoldOp {
    Mean,
    Min,
    Max,
    StdDev,
    Count,
}

impl FoldOp {
    fn of(op: Composite) -> Option<FoldOp> {
        match op {
            Composite::Mean => Some(FoldOp::Mean),
            Composite::Min => Some(FoldOp::Min),
            Composite::Max => Some(FoldOp::Max),
            Composite::StdDev => Some(FoldOp::StdDev),
            Composite::Count => Some(FoldOp::Count),
            Composite::Latest
            | Composite::Median
            | Composite::Percentile(_)
            | Composite::GapFill { .. } => None,
        }
    }
}

/// one pixel's running state: how many items had a value there, plus the
/// running sum, extreme or mean the op folds beside it
#[derive(Clone, Copy)]
struct PixelFold {
    count: u32,
    value: f64,
    /// welford's running sum of squared deviations, `StdDev` alone
    squared_deviations: f64,
}

impl PixelFold {
    fn new(op: FoldOp) -> PixelFold {
        let value = match op {
            FoldOp::Min => f64::INFINITY,
            FoldOp::Max => f64::NEG_INFINITY,
            FoldOp::Mean | FoldOp::StdDev | FoldOp::Count => 0.0,
        };
        PixelFold {
            count: 0,
            value,
            squared_deviations: 0.0,
        }
    }

    /// items arrive in the same order the stack path sees them, so summing
    /// as they land matches its sum term for term
    fn absorb(&mut self, value: f64, op: FoldOp) {
        self.count += 1;
        match op {
            FoldOp::Count => {}
            FoldOp::Min => self.value = self.value.min(value),
            FoldOp::Max => self.value = self.value.max(value),
            FoldOp::Mean => self.value += value,
            FoldOp::StdDev => {
                let from_old_mean = value - self.value;
                self.value += from_old_mean / f64::from(self.count);
                self.squared_deviations += from_old_mean * (value - self.value);
            }
        }
    }

    fn finish(&self, op: FoldOp) -> f64 {
        if self.count == 0 {
            return f64::NAN;
        }
        let count = f64::from(self.count);
        match op {
            FoldOp::Count => count,
            FoldOp::Min | FoldOp::Max => self.value,
            FoldOp::Mean => self.value / count,
            FoldOp::StdDev => (self.squared_deviations / count).sqrt(),
        }
    }
}

/// running state for one window, one plane of pixels per band. its size is
/// the window's, never the stack's
struct WindowFold {
    op: FoldOp,
    cols: usize,
    rows: usize,
    planes: Vec<Vec<PixelFold>>,
}

impl WindowFold {
    fn new(op: FoldOp, bands: u16, cols: usize, rows: usize) -> WindowFold {
        WindowFold {
            op,
            cols,
            rows,
            planes: (0..usize::from(bands))
                .map(|_| vec![PixelFold::new(op); cols * rows])
                .collect(),
        }
    }

    /// only finite values fold in, so min and max cannot take a NaN and a
    /// pixel no item had a value at stays nodata, count included
    fn absorb(&mut self, chunk: &RasterChunk) -> Result<()> {
        for (plane, band) in self.planes.iter_mut().zip(chunk.bands.bands()) {
            let band = band.to_raster()?;
            for (pixel, value) in plane.iter_mut().zip(band.data()) {
                if value.is_finite() {
                    pixel.absorb(*value, self.op);
                }
            }
        }
        Ok(())
    }

    fn finish(self, req: &WindowReq, crs: Crs, dtypes: &BandDtypes) -> Result<RasterChunk> {
        let planes = self
            .planes
            .iter()
            .enumerate()
            .map(|(bi, plane)| {
                let data = plane.iter().map(|pixel| pixel.finish(self.op)).collect();
                narrowed(dtypes.band(bi), self.cols, self.rows, req.resolution, data)
            })
            .collect::<Result<_>>()?;
        Ok(RasterChunk {
            bands: RasterBands::new(planes)?,
            bbox: req.bbox,
            resolution: req.resolution,
            crs,
        })
    }
}

/// each chunk folds into the running state and is dropped with the wave
fn fold_wave(
    mut fold: Option<WindowFold>,
    chunks: Vec<RasterChunk>,
    bands: u16,
    op: FoldOp,
) -> Result<Option<WindowFold>> {
    for chunk in chunks {
        fold.get_or_insert_with(|| WindowFold::new(op, bands, chunk.width(), chunk.height()))
            .absorb(&chunk)?;
    }
    Ok(fold)
}

/// the folding twin of `reduce_window`: items are read in waves and each
/// wave is folded away before the next is read, so peak residency is one
/// wave plus the running state rather than the whole stack
async fn fold_window(
    inner: &Arc<Inner>,
    items: &[Arc<Item>],
    req: &WindowReq,
    op: FoldOp,
) -> Result<Option<RasterChunk>> {
    let mut fold: Option<WindowFold> = None;
    for wave in items.chunks(MAX_PARALLEL_ITEM_READS) {
        let chunks = read_items(inner, wave, req, &req.bbox).await?;
        let bands = inner.bands;
        fold = crate::engine::offload(move || fold_wave(fold, chunks, bands, op)).await?;
    }
    let Some(fold) = fold else {
        return Ok(None);
    };
    let (inner, req) = (inner.clone(), *req);
    crate::engine::offload(move || {
        fold.finish(&req, inner.crs.clone(), &inner.dtypes)
            .map(Some)
    })
    .await
}

fn clear_cells_past(extent: &Bbox, req: &WindowReq, band: &mut terrano_core::Raster) {
    let cols = band.width();
    for (index, value) in band.data_mut().iter_mut().enumerate() {
        let x = req.bbox.min_x + ((index % cols) as f64 + 0.5) * req.resolution;
        let y = req.bbox.max_y - ((index / cols) as f64 + 0.5) * req.resolution;
        let inside = (extent.min_x..=extent.max_x).contains(&x)
            && (extent.min_y..=extent.max_y).contains(&y);
        if !inside {
            *value = f64::NAN;
        }
    }
}

// items decoded at once by one gap fill, a date is one item or two where tiles overlap
const GAP_FILL_WAVE: usize = 8;

async fn gap_filled_window(
    inner: &Arc<Inner>,
    items: Vec<Arc<Item>>,
    req: &WindowReq,
    filled_date: i64,
    longest_gap_days: u32,
    days_band: bool,
) -> Result<RasterChunk> {
    let mut dated = items
        .into_iter()
        .map(|item| {
            let epoch_ms = parse_rfc3339(&item.datetime)?;
            Ok((utc_date(epoch_ms) - filled_date, epoch_ms, item))
        })
        .collect::<Result<Vec<(i64, i64, Arc<Item>)>>>()?;
    // chunks list items in different orders, so items of one instant need an order of their own
    dated.sort_by(|(a_days, a_ms, a), (b_days, b_ms, b)| {
        (a_days.abs(), b_ms, &a.hrefs).cmp(&(b_days.abs(), a_ms, &b.hrefs))
    });
    let mut fill = GapFill::new(
        (req.bbox.width() / req.resolution).round() as usize,
        (req.bbox.height() / req.resolution).round() as usize,
        req.resolution,
        usize::from(inner.bands),
        f64::from(longest_gap_days),
    );
    for wave in dated.chunks(GAP_FILL_WAVE) {
        let (days, items): (Vec<f64>, Vec<Arc<Item>>) = wave
            .iter()
            .map(|(days, _, item)| (*days as f64, item.clone()))
            .unzip();
        if fill.is_settled_from(days[0].abs()) {
            break;
        }
        let chunks = read_items(inner, &items, req, &req.bbox).await?;
        fill = crate::engine::offload(move || -> Result<GapFill> {
            for (chunk, days) in chunks.into_iter().zip(days) {
                let bands = chunk
                    .bands
                    .bands()
                    .iter()
                    .map(|band| band.to_raster())
                    .collect::<core::result::Result<Vec<_>, _>>()?;
                fill.add_date(&bands, days)?;
            }
            Ok(fill)
        })
        .await?;
    }
    let (req, crs, extent) = (*req, inner.crs.clone(), inner.extent);
    crate::engine::offload(move || {
        let filled = fill.finish();
        let mut bands = filled.bands;
        if days_band {
            bands.push(filled.days_to_nearest_clear);
        }
        // the search covers the extent alone, so cells past it lack the scenes that do not touch it
        for band in &mut bands {
            clear_cells_past(&extent, &req, band);
        }
        Ok(RasterChunk {
            bands: RasterBands::from_rasters(bands)?,
            bbox: req.bbox,
            resolution: req.resolution,
            crs,
        })
    })
    .await
}

const MIN_PERCENT: f64 = 0.0;
const MAX_PERCENT: f64 = 100.0;

/// reduce one pixel's finite values across items. `vals` holds only finite
/// values, so min and max cannot fold a NaN into the answer, and a pixel
/// no item had a value at stays nodata, count included. only median and
/// percentile reach this from a pull, the folding reducers keep their arm
/// as the reference `fold_matches_the_stack_reduction` pins them against
pub fn reduce_values(vals: &mut [f64], op: Composite) -> f64 {
    if vals.is_empty() {
        return f64::NAN;
    }
    match op {
        // items arrive most-recent-first, so the first value is the latest
        Composite::Latest => vals[0],
        Composite::Mean => vals.iter().sum::<f64>() / vals.len() as f64,
        Composite::Min => vals.iter().copied().fold(f64::INFINITY, f64::min),
        Composite::Max => vals.iter().copied().fold(f64::NEG_INFINITY, f64::max),
        Composite::Median => {
            vals.sort_by(f64::total_cmp);
            let mid = vals.len() / 2;
            if vals.len() % 2 == 1 {
                vals[mid]
            } else {
                (vals[mid - 1] + vals[mid]) / 2.0
            }
        }
        Composite::Percentile(percent) => {
            vals.sort_by(f64::total_cmp);
            let rank =
                percent.clamp(MIN_PERCENT, MAX_PERCENT) / MAX_PERCENT * (vals.len() - 1) as f64;
            let below = rank.floor() as usize;
            let above = rank.ceil() as usize;
            vals[below] + (vals[above] - vals[below]) * (rank - below as f64)
        }
        Composite::StdDev => {
            let mean = vals.iter().sum::<f64>() / vals.len() as f64;
            let variance =
                vals.iter().map(|v| (v - mean) * (v - mean)).sum::<f64>() / vals.len() as f64;
            variance.sqrt()
        }
        Composite::Count => vals.len() as f64,
        Composite::GapFill { .. } => unreachable!("a gap fill needs the date of every value"),
    }
}

impl Source for StacSrc {
    fn identity(&self) -> String {
        // the remote items behind a search can change, the search is all
        // there is to name
        let search = &self.inner.search;
        format!(
            "StacSrc api={:?} collection={:?} assets={:?} bbox={:?} datetime={:?} composite={:?} value_kinds={:?} item_mask={:?} crs={:?} bands={}",
            search.api,
            search.collection,
            search.assets,
            search.bbox,
            search.datetime,
            search.composite,
            search.value_kinds,
            search.item_mask,
            self.crs,
            self.bands
        )
    }

    fn constraint(&self) -> Constraint {
        Constraint::Produces(CapsSet::one(CapsPattern::Raster(RasterPattern {
            dtypes: SetField::one(self.inner.dtypes.clone()),
            bands: SetField::one(self.bands),
            crs: SetField::one(self.crs.clone()),
            resolution: ResRange::at_least(self.inner.base_resolution),
            chunk_px: SetField::Any,
            value_kinds: SetField::one(self.value_kinds.clone()),
            masked: SetField::one(false),
        })))
    }

    fn grid(&self) -> GridSpec {
        GridSpec {
            origin_x: self.origin_x,
            origin_y: self.origin_y,
            base_resolution: self.inner.base_resolution,
            chunk_px: 256,
            chunk_px_halving_levels: 0,
        }
    }

    fn extent(&self) -> Option<Bbox> {
        Some(self.inner.extent)
    }

    fn data_bounds(&self) -> Option<Bbox> {
        // stac pulls search past the anchor bbox, so items lie outside the extent
        None
    }

    fn time_varying(&self) -> bool {
        true
    }

    fn sun_position(&self) -> Option<SunPosition> {
        self.inner.sun
    }

    fn refresh(&self) -> BoxFuture<'_, Result<Option<Bbox>>> {
        if !self.inner.search.polled {
            return Box::pin(async { Ok(None) });
        }
        let inner = self.inner.clone();
        Box::pin(crate::engine::offload(move || inner.repeat_searches()))
    }

    fn read<'a>(&'a self, req: &'a WindowReq) -> BoxFuture<'a, Result<Chunk>> {
        let inner = self.inner.clone();
        let req = *req;
        Box::pin(async move {
            let searched = req.with_time(inner.search.searched_time(req.time)?);
            let items = {
                let inner = inner.clone();
                crate::engine::offload(move || inner.intersecting_items(&searched)).await?
            };
            let composite = inner.search.composite;
            if let Composite::GapFill {
                longest_gap_days,
                days_band,
            } = composite
            {
                let filled_date = inner.search.filled_date(req.time)?;
                return gap_filled_window(
                    &inner,
                    items,
                    &req,
                    filled_date,
                    longest_gap_days,
                    days_band,
                )
                .await
                .map(Chunk::Raster);
            }
            let merged = if composite == Composite::Latest {
                latest_window(&inner, &items, &req).await?
            } else if let Some(op) = FoldOp::of(composite) {
                fold_window(&inner, &items, &req, op).await?
            } else {
                reduce_window(&inner, &items, &req, composite).await?
            };
            match merged {
                Some(chunk) => Ok(Chunk::Raster(chunk)),
                None => {
                    crate::engine::offload(move || {
                        inner.empty(&req, &inner.dtypes).map(Chunk::Raster)
                    })
                    .await
                }
            }
        })
    }
}

#[cfg(test)]
mod strip_tests {
    use super::*;

    const STRIP_RES: f64 = 10.0;

    fn window(cols: usize, rows: usize) -> WindowReq {
        WindowReq {
            bbox: Bbox {
                min_x: 300.0,
                min_y: 700.0,
                max_x: 300.0 + cols as f64 * STRIP_RES,
                max_y: 700.0 + rows as f64 * STRIP_RES,
            },
            resolution: STRIP_RES,
            time: None,
        }
    }

    #[test]
    fn strips_tile_the_window_and_hold_the_budget() {
        for (cols, rows, bands, depth) in [
            (1000, 1000, 1u16, 1usize),
            (1000, 1000, 1, 100),
            (600, 400, 3, 40),
            (2048, 2048, 4, 500),
            (37, 41, 2, 7),
        ] {
            let req = window(cols, rows);
            let strip_rows = rows_per_strip(cols, rows, bands, depth);
            let strips = row_strips(&req, rows, strip_rows);
            let counted: usize = strips
                .iter()
                .map(|s| (s.bbox.height() / STRIP_RES).round() as usize)
                .sum();
            assert_eq!(counted, rows, "{cols}x{rows} b{bands} d{depth}");
            assert_eq!(strips[0].bbox.max_y, req.bbox.max_y);
            assert_eq!(strips.last().unwrap().bbox.min_y, req.bbox.min_y);
            for pair in strips.windows(2) {
                assert_eq!(pair[0].bbox.min_y, pair[1].bbox.max_y);
                assert_eq!(pair[0].bbox.min_x, req.bbox.min_x);
                assert_eq!(pair[0].bbox.max_x, req.bbox.max_x);
            }
            let held = cols * strip_rows * usize::from(bands) * depth;
            assert!(
                held <= STACK_VALUE_BUDGET || strip_rows == 1,
                "{cols}x{rows} b{bands} d{depth} holds {held} values a strip"
            );
        }
    }

    fn item_over(name: &str, bbox: Bbox) -> Arc<Item> {
        Arc::new(Item {
            hrefs: vec![name.to_string()],
            datetime: String::new(),
            sun: None,
            bboxes: vec![bbox],
            reprojection: None,
            readers: Vec::new(),
        })
    }

    /// rows `from..to` of the window as a footprint
    fn rows_bbox(req: &WindowReq, from: usize, to: usize) -> Bbox {
        Bbox {
            max_y: req.bbox.max_y - from as f64 * STRIP_RES,
            min_y: req.bbox.max_y - to as f64 * STRIP_RES,
            ..req.bbox
        }
    }

    #[test]
    fn a_strip_takes_only_the_items_its_rows_touch() {
        let (cols, rows) = (40, 30);
        let req = window(cols, rows);
        let items = vec![
            item_over("top", rows_bbox(&req, 0, 10)),
            item_over("bottom", rows_bbox(&req, 20, 30)),
        ];
        let names = |bbox: &Bbox| -> Vec<String> {
            items_intersecting(&items, bbox)
                .iter()
                .map(|item| item.hrefs[0].clone())
                .collect()
        };
        assert_eq!(names(&req.bbox), ["top", "bottom"]);

        let strips = row_strips(&req, rows, 10);
        assert_eq!(strips.len(), 3);
        assert_eq!(names(&strips[0].bbox), ["top"]);
        assert!(names(&strips[1].bbox).is_empty());
        assert_eq!(names(&strips[2].bbox), ["bottom"]);
    }

    #[test]
    fn a_stack_inside_the_budget_reads_as_one_strip() {
        let (cols, rows, depth) = (256, 256, 16);
        let strip_rows = rows_per_strip(cols, rows, 1, depth);
        let req = window(cols, rows);
        let strips = row_strips(&req, rows, strip_rows);
        assert_eq!(strips.len(), 1);
        assert_eq!(strips[0], req);
    }
}

#[cfg(test)]
mod fold_tests {
    use super::*;

    const FOLD_COLS: usize = 7;
    const FOLD_ROWS: usize = 5;
    const FOLD_BANDS: u16 = 2;
    const FOLD_RES: f64 = 10.0;

    /// items per wave, small enough that a nine-item stack crosses two wave
    /// boundaries and ends on a short one
    const FOLD_WAVE: usize = 4;

    const FOLD_REQ: WindowReq = WindowReq {
        bbox: Bbox {
            min_x: 0.0,
            min_y: 0.0,
            max_x: FOLD_COLS as f64 * FOLD_RES,
            max_y: FOLD_ROWS as f64 * FOLD_RES,
        },
        resolution: FOLD_RES,
        time: None,
    };

    /// thirds, so a pixel's stack summed in another order would not round
    /// back to the same f64
    fn value(item: usize, band: usize, pixel: usize) -> f64 {
        (item as f64 * 13.0 + band as f64 * 101.0 + pixel as f64 * 7.0) / 3.0
    }

    /// nodata varying with item, band and pixel, so pixels come out one
    /// deep, several deep, and (pixel 0) covered by no item at all
    fn holed(item: usize, band: usize, pixel: usize) -> bool {
        pixel == 0 || (pixel + band + item).is_multiple_of(5)
    }

    fn stack(items: usize) -> Vec<RasterChunk> {
        (0..items)
            .map(|item| {
                let planes = (0..usize::from(FOLD_BANDS))
                    .map(|band| {
                        let data = (0..FOLD_COLS * FOLD_ROWS)
                            .map(|pixel| match holed(item, band, pixel) {
                                true => f64::NAN,
                                false => value(item, band, pixel),
                            })
                            .collect();
                        terrano_core::Raster::from_vec(
                            FOLD_COLS,
                            FOLD_ROWS,
                            data,
                            FOLD_RES,
                            f64::NAN,
                        )
                        .unwrap()
                    })
                    .collect();
                RasterChunk {
                    bands: RasterBands::from_rasters(planes).unwrap(),
                    bbox: FOLD_REQ.bbox,
                    resolution: FOLD_RES,
                    crs: Crs::wgs84(),
                }
            })
            .collect()
    }

    fn fold_in_waves(chunks: &[RasterChunk], op: FoldOp) -> RasterChunk {
        let mut fold = None;
        for wave in chunks.chunks(FOLD_WAVE) {
            fold = fold_wave(fold, wave.to_vec(), FOLD_BANDS, op).unwrap();
        }
        fold.unwrap()
            .finish(&FOLD_REQ, Crs::wgs84(), &BandDtypes::from(Dtype::F64))
            .unwrap()
    }

    fn assert_matches(stacked: &RasterChunk, folded: &RasterChunk, tolerance: f64, what: &str) {
        let (mut covered, mut bare) = (0, 0);
        for (bi, band) in stacked.bands.bands().iter().enumerate() {
            let got = folded.bands.band(bi).unwrap().to_raster().unwrap();
            let got = got.data();
            let band = band.to_raster().unwrap();
            for (pixel, want) in band.data().iter().enumerate() {
                let got = got[pixel];
                if want.is_nan() {
                    bare += 1;
                    assert!(
                        got.is_nan(),
                        "{what} band {bi} px {pixel}: {got}, want nodata"
                    );
                    continue;
                }
                covered += 1;
                assert!(
                    (got - want).abs() <= tolerance,
                    "{what} band {bi} px {pixel}: {got} vs {want}"
                );
            }
        }
        assert!(covered > 0 && bare > 0, "{what} missed the nodata case");
    }

    #[test]
    fn fold_matches_the_stack_reduction() {
        let chunks = stack(9);
        for (composite, op) in [
            (Composite::Mean, FoldOp::Mean),
            (Composite::Min, FoldOp::Min),
            (Composite::Max, FoldOp::Max),
            (Composite::Count, FoldOp::Count),
        ] {
            let stacked =
                reduce_chunks(&chunks, &FOLD_REQ, FOLD_BANDS, Crs::wgs84(), composite).unwrap();
            let folded = fold_in_waves(&chunks, op);
            assert_matches(&stacked, &folded, 0.0, &format!("{composite:?}"));
        }

        // welford rounds along a different path than the two-pass stack
        // variance, so this one agrees to precision, not bit for bit
        let stacked = reduce_chunks(
            &chunks,
            &FOLD_REQ,
            FOLD_BANDS,
            Crs::wgs84(),
            Composite::StdDev,
        )
        .unwrap();
        assert_matches(
            &stacked,
            &fold_in_waves(&chunks, FoldOp::StdDev),
            1e-9,
            "StdDev",
        );
    }
}

#[cfg(test)]
mod cache_tests {
    use super::*;

    fn result(item_pool: &ItemPool, id: usize, matches: usize) -> Arc<SearchResult> {
        let href = format!("https://example.test/{id}.tif");
        let item = Arc::new(Item {
            hrefs: vec![href.clone()],
            datetime: String::new(),
            sun: None,
            bboxes: vec![Bbox::new(0.0, 0.0, 1.0, 1.0)],
            reprojection: None,
            readers: Vec::new(),
        });
        item_pool
            .lock()
            .unwrap()
            .insert(href, Arc::downgrade(&item));
        Arc::new(SearchResult {
            items: vec![item; matches],
            item_pool: item_pool.clone(),
        })
    }

    #[test]
    fn search_cache_evicts_the_least_recently_used_entry() {
        let item_pool = Arc::new(Mutex::new(HashMap::new()));
        let mut cache = SearchCache::default();
        for index in 0..MAX_CACHED_SEARCHES {
            cache.insert(
                (SearchArea::Block(index as i32, 0), None),
                result(&item_pool, index, 0),
            );
        }
        cache.get(&(SearchArea::Block(0, 0), None)).unwrap();
        cache.insert(
            (SearchArea::Block(MAX_CACHED_SEARCHES as i32, 0), None),
            result(&item_pool, MAX_CACHED_SEARCHES, 0),
        );

        assert_eq!(cache.entries.len(), MAX_CACHED_SEARCHES);
        assert!(cache.entries.contains_key(&(SearchArea::Block(0, 0), None)));
        assert!(!cache.entries.contains_key(&(SearchArea::Block(1, 0), None)));
    }

    #[test]
    fn search_cache_bounds_match_references() {
        let item_pool = Arc::new(Mutex::new(HashMap::new()));
        let mut cache = SearchCache::default();
        let matches_per_search = MAX_SEARCH_ITEMS;
        let searches = MAX_CACHED_SEARCH_MATCHES / matches_per_search + 1;
        for index in 0..searches {
            cache.insert(
                (SearchArea::Block(index as i32, 0), None),
                result(&item_pool, index, matches_per_search),
            );
        }

        assert!(cache.match_references <= MAX_CACHED_SEARCH_MATCHES);
        assert_eq!(
            cache.match_references,
            cache
                .entries
                .values()
                .map(|entry| entry.result.items.len())
                .sum::<usize>()
        );
    }

    #[test]
    fn active_result_survives_eviction_and_releases_its_item() {
        let item_pool = Arc::new(Mutex::new(HashMap::new()));
        let mut cache = SearchCache::default();
        let active = result(&item_pool, 0, 1);
        cache.insert((SearchArea::Block(0, 0), None), active.clone());
        for index in 1..=MAX_CACHED_SEARCHES {
            cache.insert(
                (SearchArea::Block(index as i32, 0), None),
                result(&item_pool, index, 0),
            );
        }

        assert!(!cache.entries.contains_key(&(SearchArea::Block(0, 0), None)));
        assert_eq!(active.items.len(), 1);
        drop(active);
        assert!(
            !item_pool
                .lock()
                .unwrap()
                .contains_key("https://example.test/0.tif")
        );
    }
}

#[cfg(test)]
mod item_crs_tests {
    use super::*;
    use projicio_core::iso19111::authority_factory::create_coordinate_reference_system;
    use projicio_core::iso19111::{Criterion, WktDialect, WktLayout};
    use serde_json::json;

    fn utm_32_without_its_code() -> projicio_core::iso19111::Crs {
        let mut crs = create_coordinate_reference_system(32632).unwrap();
        let projicio_core::iso19111::Crs::Projected(projected) = &mut crs else {
            panic!("EPSG:32632 is projected");
        };
        projected.identifiers.clear();
        projected.name = "UTM 32N renamed".to_string();
        crs
    }

    fn feature(properties: serde_json::Value, assets: serde_json::Value) -> serde_json::Value {
        json!({ "id": "scene", "properties": properties, "assets": assets })
    }

    fn asset_names(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    fn assert_utm_32_without_its_code(crs: &Crs) {
        assert_eq!(crs.epsg(), None);
        let read = crs.projicio().unwrap();
        assert!(
            read.is_equivalent_to(&utm_32_without_its_code(), Criterion::Equivalent),
            "{read:?}"
        );
    }

    #[test]
    fn proj_code_comes_before_proj_epsg() {
        let f = feature(
            json!({ "proj:code": "EPSG:32633", "proj:epsg": 32632 }),
            json!({ "data": {} }),
        );
        let crs = item_crs(&f, &asset_names(&["data"])).unwrap().unwrap();
        assert_eq!(crs.epsg(), Some(32633));
    }

    #[test]
    fn a_null_proj_epsg_falls_through_to_a_wkt2_without_a_code() {
        let wkt2 = utm_32_without_its_code()
            .to_wkt(WktDialect::Wkt2_2019, WktLayout::SingleLine)
            .unwrap();
        let f = feature(
            json!({ "proj:epsg": null, "proj:wkt2": wkt2 }),
            json!({ "data": {} }),
        );
        assert_utm_32_without_its_code(&item_crs(&f, &asset_names(&["data"])).unwrap().unwrap());
    }

    #[test]
    fn an_asset_field_overrides_the_item_property_even_when_null() {
        let projjson: serde_json::Value =
            serde_json::from_str(&utm_32_without_its_code().to_projjson()).unwrap();
        let f = feature(
            json!({ "proj:epsg": 32633 }),
            json!({ "data": { "proj:epsg": null, "proj:projjson": projjson } }),
        );
        assert_utm_32_without_its_code(&item_crs(&f, &asset_names(&["data"])).unwrap().unwrap());
    }

    #[test]
    fn an_item_with_an_asset_lacking_a_crs_field_gives_no_crs() {
        let f = feature(
            json!({ "datetime": "2024-06-01T00:00:00Z" }),
            json!({ "red": { "proj:code": "EPSG:32632" }, "nir": {} }),
        );
        assert_eq!(
            item_crs(&f, &asset_names(&["red"])).unwrap(),
            Some(Crs::from_epsg(32632).unwrap())
        );
        assert_eq!(item_crs(&f, &asset_names(&["red", "nir"])).unwrap(), None);
        assert_eq!(item_crs(&f, &asset_names(&["nir"])).unwrap(), None);
    }

    #[test]
    fn assets_giving_different_crss_fail() {
        let f = feature(
            json!({}),
            json!({
                "red": { "proj:code": "EPSG:32632" },
                "nir": { "proj:code": "EPSG:32633" }
            }),
        );
        let message = item_crs(&f, &asset_names(&["red", "nir"]))
            .unwrap_err()
            .to_string();
        assert!(message.contains("different crs"), "{message}");
    }
}
