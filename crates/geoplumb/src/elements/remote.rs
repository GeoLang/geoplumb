use std::collections::HashMap;
use std::sync::{Arc, Condvar, LazyLock, Mutex};

use object_store::aws::AmazonS3Builder;
use object_store::azure::MicrosoftAzureBuilder;
use object_store::gcp::GoogleCloudStorageBuilder;
use object_store::{
    BackoffConfig, GetOptions, GetRange, ObjectMeta, ObjectStore, ObjectStoreExt, RetryConfig,
};
use terrano_core::RangeRead;

use crate::error::{Error, Result};

/// range-request transport for remote cogs. blocking to its caller, so
/// it must run off the async runtime, which `CogSrc::read` already does,
/// but fetches run multiplexed on a small dedicated runtime: a
/// `read_ranges` call fetches all its misses concurrently. transient
/// faults (send errors, 5xx, 429, short or failed bodies) retry with
/// backoff
pub struct RemoteRange {
    url: String,
    protocol: RemoteProtocol,
}

enum RemoteProtocol {
    Http { pinned: Option<PinnedVersion> },
    Store(StoreObject),
}

struct StoreObject {
    store: Arc<dyn ObjectStore>,
    path: object_store::path::Path,
    pinned: Option<ObjectMeta>,
    signed_s3: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum CloudScheme {
    S3,
    Gs,
    Az,
}

type BucketStores = HashMap<(CloudScheme, String), Arc<dyn ObjectStore>>;

static STORES: LazyLock<Mutex<BucketStores>> = LazyLock::new(|| Mutex::new(HashMap::new()));

fn aws_no_sign_request() -> Result<bool> {
    let Ok(value) = std::env::var("AWS_NO_SIGN_REQUEST") else {
        return Ok(false);
    };
    match value.to_ascii_uppercase().as_str() {
        "YES" | "TRUE" | "ON" | "1" => Ok(true),
        "NO" | "FALSE" | "OFF" | "0" => Ok(false),
        _ => Err(Error::Source(format!(
            "AWS_NO_SIGN_REQUEST is {value:?}, not YES or NO"
        ))),
    }
}

fn shared_store(url: &str, scheme: CloudScheme, bucket: &str) -> Result<Arc<dyn ObjectStore>> {
    let key = (scheme, bucket.to_string());
    let mut stores = STORES.lock().unwrap();
    if let Some(store) = stores.get(&key) {
        return Ok(store.clone());
    }
    let retry = RetryConfig {
        max_retries: RANGE_ATTEMPTS as usize - 1,
        backoff: BackoffConfig {
            init_backoff: RANGE_BACKOFF,
            max_backoff: RANGE_BACKOFF * 16,
            base: 4.0,
        },
        retry_timeout: std::time::Duration::from_secs(30),
    };
    let built: object_store::Result<Arc<dyn ObjectStore>> = match scheme {
        CloudScheme::S3 => AmazonS3Builder::from_env()
            .with_url(url)
            .with_skip_signature(aws_no_sign_request()?)
            .with_retry(retry)
            .build()
            .map(|store| Arc::new(store) as _),
        CloudScheme::Gs => GoogleCloudStorageBuilder::from_env()
            .with_url(url)
            .with_retry(retry)
            .build()
            .map(|store| Arc::new(store) as _),
        CloudScheme::Az => MicrosoftAzureBuilder::from_env()
            .with_url(url)
            .with_retry(retry)
            .build()
            .map(|store| Arc::new(store) as _),
    };
    let store = built.map_err(|e| Error::Source(format!("{url}: {e}")))?;
    stores.insert(key, store.clone());
    Ok(store)
}

impl StoreObject {
    fn open(url: &str, scheme: CloudScheme, rest: &str) -> Result<StoreObject> {
        let (bucket, key) = rest
            .split_once('/')
            .ok_or_else(|| Error::Source(format!("{url}: names no object after the bucket")))?;
        let path = object_store::path::Path::from_url_path(key)
            .map_err(|e| Error::Source(format!("{url}: {e}")))?;
        Ok(StoreObject {
            store: shared_store(url, scheme, bucket)?,
            path,
            pinned: None,
            signed_s3: scheme == CloudScheme::S3 && !aws_no_sign_request()?,
        })
    }

    fn failure(&self, url: &str, error: object_store::Error) -> String {
        match error {
            object_store::Error::Precondition { .. } => {
                format!("{url} changed since it was opened ({error})")
            }
            // object_store reports a failed credential lookup as a generic error
            object_store::Error::Generic { .. }
            | object_store::Error::Unauthenticated { .. }
            | object_store::Error::PermissionDenied { .. }
                if self.signed_s3 =>
            {
                format!("{url}: {error}, set AWS_NO_SIGN_REQUEST=YES to read a public bucket")
            }
            _ => format!("{url}: {error}"),
        }
    }

    async fn head(&self, url: &str) -> core::result::Result<Option<ObjectMeta>, String> {
        match self.store.head(&self.path).await {
            Ok(meta) => Ok(Some(meta)),
            Err(object_store::Error::NotFound { .. }) => Ok(None),
            Err(e) => Err(self.failure(url, e)),
        }
    }

    fn head_found(&self, url: &str) -> Result<ObjectMeta> {
        FETCH_RT
            .block_on(self.head(url))
            .map_err(Error::Source)?
            .ok_or_else(|| Error::Source(format!("{url}: not found")))
    }

    async fn fetch_range(
        &self,
        url: &str,
        offset: u64,
        len: u64,
    ) -> core::result::Result<Vec<u8>, String> {
        let mut options = GetOptions {
            range: Some(GetRange::Bounded(offset..offset + len)),
            ..GetOptions::default()
        };
        if let Some(pinned) = &self.pinned {
            match &pinned.e_tag {
                Some(tag) => options.if_match = Some(tag.clone()),
                None => options.if_unmodified_since = Some(pinned.last_modified),
            }
        }
        let fetched = self
            .store
            .get_opts(&self.path, options)
            .await
            .map_err(|e| self.failure(url, e))?;
        if let Some(pinned) = &self.pinned
            && fetched.meta.size != pinned.size
        {
            return Err(format!(
                "{url} changed since it was opened, the file is {} bytes, the file opened was {}",
                fetched.meta.size, pinned.size
            ));
        }
        let bytes = fetched.bytes().await.map_err(|e| self.failure(url, e))?;
        if bytes.len() as u64 != len {
            return Err(format!(
                "range returned {} bytes, wanted {len}",
                bytes.len()
            ));
        }
        Ok(bytes.to_vec())
    }

    async fn fetch_object(&self, url: &str) -> core::result::Result<Option<Vec<u8>>, String> {
        match self.store.get(&self.path).await {
            Ok(fetched) => {
                let bytes = fetched.bytes().await.map_err(|e| self.failure(url, e))?;
                Ok(Some(bytes.to_vec()))
            }
            Err(object_store::Error::NotFound { .. }) => Ok(None),
            Err(e) => Err(self.failure(url, e)),
        }
    }
}

struct PinnedVersion {
    request_header: reqwest::header::HeaderName,
    response_header: reqwest::header::HeaderName,
    value: reqwest::header::HeaderValue,
    length: u64,
}

const RANGE_ATTEMPTS: u32 = 3;
const RANGE_BACKOFF: std::time::Duration = std::time::Duration::from_millis(200);

/// transfers in flight across the process, however many readers are
/// mid-read. queued transfers wait on a semaphore, not a thread
const MAX_PARALLEL_TRANSFERS: usize = 48;

static FETCH_RT: LazyLock<tokio::runtime::Runtime> = LazyLock::new(|| {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("range-fetch")
        .enable_all()
        .build()
        .expect("fetch runtime never fails to build")
});

const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
const READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

static FETCH_CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_TIMEOUT)
        .build()
        .expect("the fetch client never fails to build")
});

static TRANSFER_PERMITS: LazyLock<tokio::sync::Semaphore> =
    LazyLock::new(|| tokio::sync::Semaphore::new(MAX_PARALLEL_TRANSFERS));

fn check_pinned_version(
    pinned: &PinnedVersion,
    headers: &reqwest::header::HeaderMap,
) -> core::result::Result<(), String> {
    let value = headers.get(&pinned.response_header);
    if value != Some(&pinned.value) {
        return Err(format!(
            "{} is {value:?}, the file opened had {:?}",
            pinned.response_header, pinned.value
        ));
    }
    // http Content-Range has the form "bytes first-last/total"
    let length = headers
        .get(reqwest::header::CONTENT_RANGE)
        .and_then(|range| range.to_str().ok())
        .and_then(|range| range.rsplit_once('/'))
        .and_then(|(_, total)| total.parse::<u64>().ok());
    if length != Some(pinned.length) {
        return Err(format!(
            "the file is {length:?} bytes, the file opened was {}",
            pinned.length
        ));
    }
    Ok(())
}

/// one fetch attempt, the bool says whether the failure is transient
async fn fetch_once(
    range: &RemoteRange,
    offset: u64,
    len: u64,
) -> core::result::Result<Vec<u8>, (bool, String)> {
    match &range.protocol {
        RemoteProtocol::Http { pinned } => {
            fetch_http_range(&range.url, pinned.as_ref(), offset, len).await
        }
        // object_store retries transient failures itself
        RemoteProtocol::Store(object) => object
            .fetch_range(&range.url, offset, len)
            .await
            .map_err(|detail| (false, detail)),
    }
}

async fn fetch_http_range(
    url: &str,
    pinned: Option<&PinnedVersion>,
    offset: u64,
    len: u64,
) -> core::result::Result<Vec<u8>, (bool, String)> {
    let end = offset + len - 1;
    let mut request = FETCH_CLIENT
        .get(url)
        .header(reqwest::header::RANGE, format!("bytes={offset}-{end}"));
    if let Some(pinned) = pinned {
        request = request.header(&pinned.request_header, &pinned.value);
    }
    let resp = request
        .send()
        .await
        .map_err(|e| (true, format!("range request failed: {e}")))?;
    let status = resp.status();
    if status == reqwest::StatusCode::PRECONDITION_FAILED {
        return Err((
            false,
            format!("{url} changed since it was opened (status {status})"),
        ));
    }
    if status.is_client_error() || status.is_server_error() {
        let transient =
            status.is_server_error() || status == reqwest::StatusCode::TOO_MANY_REQUESTS;
        return Err((transient, format!("range request failed: status {status}")));
    }
    if status != reqwest::StatusCode::PARTIAL_CONTENT {
        return Err((
            false,
            format!("server ignored the range header (status {status})"),
        ));
    }
    if let Some(pinned) = pinned {
        check_pinned_version(pinned, resp.headers()).map_err(|detail| {
            (
                false,
                format!("{url} changed since it was opened, {detail}"),
            )
        })?;
    }
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| (true, format!("range body read failed: {e}")))?;
    if bytes.len() as u64 != len {
        return Err((
            true,
            format!("range returned {} bytes, wanted {len}", bytes.len()),
        ));
    }
    Ok(bytes.to_vec())
}

async fn fetch_object_once(
    range: &RemoteRange,
) -> core::result::Result<Option<Vec<u8>>, (bool, String)> {
    let url = match &range.protocol {
        RemoteProtocol::Http { .. } => &range.url,
        RemoteProtocol::Store(object) => {
            return object
                .fetch_object(&range.url)
                .await
                .map_err(|detail| (false, detail));
        }
    };
    let resp = FETCH_CLIENT
        .get(url)
        .send()
        .await
        .map_err(|e| (true, format!("request failed: {e}")))?;
    let status = resp.status();
    if status == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if status.is_client_error() || status.is_server_error() {
        let transient =
            status.is_server_error() || status == reqwest::StatusCode::TOO_MANY_REQUESTS;
        return Err((transient, format!("request failed: status {status}")));
    }
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| (true, format!("body read failed: {e}")))?;
    Ok(Some(bytes.to_vec()))
}

async fn retried<T, F, Attempt>(attempt: F) -> core::result::Result<T, terrano_core::Error>
where
    F: Fn() -> Attempt,
    Attempt: std::future::Future<Output = core::result::Result<T, (bool, String)>>,
{
    let _permit = TRANSFER_PERMITS
        .acquire()
        .await
        .expect("semaphore is never closed");
    let mut attempts = 0;
    let mut delay = RANGE_BACKOFF;
    loop {
        match attempt().await {
            Ok(fetched) => return Ok(fetched),
            Err((transient, detail)) => {
                attempts += 1;
                if !transient || attempts == RANGE_ATTEMPTS {
                    return Err(terrano_core::Error::Format(detail));
                }
                tokio::time::sleep(delay).await;
                delay *= 4;
            }
        }
    }
}

async fn fetch_range(
    range: &RemoteRange,
    offset: u64,
    len: u64,
) -> core::result::Result<Vec<u8>, terrano_core::Error> {
    retried(|| fetch_once(range, offset, len)).await
}

/// process-wide budget for cached range bytes, compressed as fetched
const RANGE_CACHE_BUDGET: usize = 256 << 20;

type RangeKey = (String, u64, u64);

enum RangeSlot {
    /// a fetch is in flight, waiters sleep on the condvar
    Pending,
    Ready {
        bytes: Arc<Vec<u8>>,
        used: u64,
    },
}

/// what `probe` found without waiting
enum Probe {
    Ready(Arc<Vec<u8>>),
    /// the key is now claimed pending, the caller must fetch and publish
    Claimed,
    /// another caller's fetch is in flight
    InFlight,
}

struct RangeState {
    slots: HashMap<RangeKey, RangeSlot>,
    bytes: usize,
    /// bumps per touch, so eviction can drop the least recently used
    tick: u64,
}

/// cog readers fetch an interior tile as the same exact byte range every
/// time, so the concurrent chunks of a pull that touch the same tile
/// dedup here instead of re-fetching it. misses are single-flight: the
/// first caller fetches while the rest wait, and an abandoned claim (the
/// fetch failed) wakes a waiter to become the fetcher
struct RangeCache {
    state: Mutex<RangeState>,
    done: Condvar,
}

static RANGE_CACHE: LazyLock<RangeCache> = LazyLock::new(|| RangeCache {
    state: Mutex::new(RangeState {
        slots: HashMap::new(),
        bytes: 0,
        tick: 0,
    }),
    done: Condvar::new(),
});

impl RangeCache {
    /// like `get_or_claim` but never waits on someone else's fetch, so a
    /// caller can collect its own claims without holding them while
    /// blocked, which is what would deadlock two callers over one url
    fn probe(&self, key: &RangeKey) -> Probe {
        let mut st = self.state.lock().unwrap();
        st.tick += 1;
        let tick = st.tick;
        match st.slots.get_mut(key) {
            Some(RangeSlot::Ready { bytes, used }) => {
                *used = tick;
                Probe::Ready(bytes.clone())
            }
            Some(RangeSlot::Pending) => Probe::InFlight,
            None => {
                st.slots.insert(key.clone(), RangeSlot::Pending);
                Probe::Claimed
            }
        }
    }

    /// cached bytes, or `None` with the key claimed pending: the caller
    /// must fetch and `publish` the result
    fn get_or_claim(&self, key: &RangeKey) -> Option<Arc<Vec<u8>>> {
        let mut st = self.state.lock().unwrap();
        loop {
            st.tick += 1;
            let tick = st.tick;
            match st.slots.get_mut(key) {
                Some(RangeSlot::Ready { bytes, used }) => {
                    *used = tick;
                    return Some(bytes.clone());
                }
                Some(RangeSlot::Pending) => st = self.done.wait(st).unwrap(),
                None => {
                    st.slots.insert(key.clone(), RangeSlot::Pending);
                    return None;
                }
            }
        }
    }

    fn publish(&self, key: &RangeKey, fetched: Option<Arc<Vec<u8>>>) {
        let mut st = self.state.lock().unwrap();
        match fetched {
            Some(bytes) => {
                st.bytes += bytes.len();
                st.tick += 1;
                let used = st.tick;
                st.slots
                    .insert(key.clone(), RangeSlot::Ready { bytes, used });
                while st.bytes > RANGE_CACHE_BUDGET {
                    let oldest = st
                        .slots
                        .iter()
                        .filter_map(|(k, s)| match s {
                            RangeSlot::Ready { bytes, used } => {
                                Some((*used, k.clone(), bytes.len()))
                            }
                            RangeSlot::Pending => None,
                        })
                        .min_by_key(|(used, _, _)| *used);
                    let Some((_, k, n)) = oldest else { break };
                    st.slots.remove(&k);
                    st.bytes -= n;
                }
            }
            None => {
                st.slots.remove(key);
            }
        }
        drop(st);
        self.done.notify_all();
    }
}

fn head_headers(url: &str) -> Result<reqwest::header::HeaderMap> {
    let named = |detail: String| Error::Source(format!("{url}: {detail}"));
    FETCH_RT.block_on(async {
        let resp = FETCH_CLIENT
            .head(url)
            .send()
            .await
            .map_err(|e| named(format!("head request failed: {e}")))?;
        if !resp.status().is_success() {
            return Err(named(format!(
                "head request failed: status {}",
                resp.status()
            )));
        }
        Ok(resp.headers().clone())
    })
}

fn http_pin(url: &str) -> Result<PinnedVersion> {
    let headers = head_headers(url)?;
    // http If-Match never matches weak etags
    let strong_etag = headers
        .get(reqwest::header::ETAG)
        .filter(|tag| !tag.as_bytes().starts_with(b"W/"));
    let length = headers
        .get(reqwest::header::CONTENT_LENGTH)
        .and_then(|length| length.to_str().ok())
        .and_then(|length| length.parse().ok())
        .ok_or_else(|| {
            Error::Source(format!(
                "{url}: head response has no content length to pin reads to"
            ))
        })?;
    match (strong_etag, headers.get(reqwest::header::LAST_MODIFIED)) {
        (Some(tag), _) => Ok(PinnedVersion {
            request_header: reqwest::header::IF_MATCH,
            response_header: reqwest::header::ETAG,
            value: tag.clone(),
            length,
        }),
        (None, Some(modified)) => Ok(PinnedVersion {
            request_header: reqwest::header::IF_UNMODIFIED_SINCE,
            response_header: reqwest::header::LAST_MODIFIED,
            value: modified.clone(),
            length,
        }),
        (None, None) => Err(Error::Source(format!(
            "{url}: head response has no strong etag or last-modified to pin reads to"
        ))),
    }
}

impl RemoteRange {
    pub fn new(url: impl Into<String>) -> Result<Self> {
        let url = url.into();
        let cloud = match url.split_once("://") {
            Some(("s3", rest)) => Some((CloudScheme::S3, rest)),
            Some(("gs", rest)) => Some((CloudScheme::Gs, rest)),
            Some(("az", rest)) => Some((CloudScheme::Az, rest)),
            _ => None,
        };
        let protocol = match cloud {
            Some((scheme, rest)) => RemoteProtocol::Store(StoreObject::open(&url, scheme, rest)?),
            None => RemoteProtocol::Http { pinned: None },
        };
        Ok(RemoteRange { url, protocol })
    }

    pub fn pinned(url: impl Into<String>) -> Result<Self> {
        let RemoteRange { url, protocol } = RemoteRange::new(url)?;
        let protocol = match protocol {
            RemoteProtocol::Http { .. } => RemoteProtocol::Http {
                pinned: Some(http_pin(&url)?),
            },
            RemoteProtocol::Store(mut object) => {
                object.pinned = Some(object.head_found(&url)?);
                RemoteProtocol::Store(object)
            }
        };
        Ok(RemoteRange { url, protocol })
    }

    pub(crate) fn url_and_pinned_version(&self) -> String {
        let pinned_as = match &self.protocol {
            RemoteProtocol::Http { pinned: None }
            | RemoteProtocol::Store(StoreObject { pinned: None, .. }) => None,
            RemoteProtocol::Http {
                pinned: Some(pinned),
            } => Some(format!(
                "{} {}",
                String::from_utf8_lossy(pinned.value.as_bytes()),
                pinned.length
            )),
            RemoteProtocol::Store(StoreObject {
                pinned: Some(meta), ..
            }) => Some(format!(
                "{} {} {}",
                meta.e_tag.as_deref().unwrap_or_default(),
                meta.last_modified.to_rfc3339(),
                meta.size
            )),
        };
        match pinned_as {
            None => self.url.clone(),
            Some(version) => format!("{} {version}", self.url),
        }
    }

    fn range_key(&self, offset: u64, len: u64) -> RangeKey {
        (self.url_and_pinned_version(), offset, len)
    }

    /// fetch one claimed range on the fetch runtime and publish it
    fn fetch_claimed(&self, key: &RangeKey) -> core::result::Result<Vec<u8>, terrano_core::Error> {
        match FETCH_RT.block_on(fetch_range(self, key.1, key.2)) {
            Ok(bytes) => {
                let bytes = Arc::new(bytes);
                RANGE_CACHE.publish(key, Some(bytes.clone()));
                Ok((*bytes).clone())
            }
            Err(e) => {
                RANGE_CACHE.publish(key, None);
                Err(e)
            }
        }
    }

    // one HEAD request, blocking
    pub fn content_length(&self) -> Result<u64> {
        self.length_if_found()?.ok_or_else(|| {
            Error::Source(format!(
                "{}: head request failed: status {}",
                self.url,
                reqwest::StatusCode::NOT_FOUND
            ))
        })
    }

    pub fn version(&self) -> Result<String> {
        let headers = match &self.protocol {
            RemoteProtocol::Http { .. } => head_headers(&self.url)?,
            RemoteProtocol::Store(object) => {
                let meta = object.head_found(&self.url)?;
                return Ok(format!(
                    "{} {} {}",
                    meta.e_tag.unwrap_or_default(),
                    meta.last_modified.to_rfc3339(),
                    meta.size
                ));
            }
        };
        let version: Vec<String> = [
            reqwest::header::ETAG,
            reqwest::header::LAST_MODIFIED,
            reqwest::header::CONTENT_LENGTH,
        ]
        .iter()
        .filter_map(|name| headers.get(name))
        .map(|value| String::from_utf8_lossy(value.as_bytes()).into_owned())
        .collect();
        if version.is_empty() {
            return Err(Error::Source(format!(
                "{}: head response has no etag, last-modified or content length to watch",
                self.url
            )));
        }
        Ok(version.join(" "))
    }

    pub(crate) fn length_if_found(&self) -> Result<Option<u64>> {
        if let RemoteProtocol::Store(object) = &self.protocol {
            let meta = FETCH_RT
                .block_on(object.head(&self.url))
                .map_err(Error::Source)?;
            return Ok(meta.map(|meta| meta.size));
        }
        let named = |detail: String| Error::Source(format!("{}: {detail}", self.url));
        FETCH_RT.block_on(async {
            let resp = FETCH_CLIENT
                .head(&self.url)
                .send()
                .await
                .map_err(|e| named(format!("head request failed: {e}")))?;
            let status = resp.status();
            if status == reqwest::StatusCode::NOT_FOUND {
                return Ok(None);
            }
            if !status.is_success() {
                return Err(named(format!("head request failed: status {status}")));
            }
            // reqwest's content_length() measures the empty HEAD body, not this header
            resp.headers()
                .get(reqwest::header::CONTENT_LENGTH)
                .ok_or_else(|| named("head response has no content length".into()))?
                .to_str()
                .ok()
                .and_then(|length| length.parse().ok())
                .map(Some)
                .ok_or_else(|| named("head response content length is not a byte count".into()))
        })
    }

    pub(crate) fn read_object(
        &self,
    ) -> core::result::Result<Option<Arc<Vec<u8>>>, terrano_core::Error> {
        // whole objects share the range cache under a length no byte range has
        let key = (self.url.clone(), 0, u64::MAX);
        if let Some(bytes) = RANGE_CACHE.get_or_claim(&key) {
            return Ok(Some(bytes));
        }
        match FETCH_RT.block_on(retried(|| fetch_object_once(self))) {
            Ok(Some(bytes)) => {
                let bytes = Arc::new(bytes);
                RANGE_CACHE.publish(&key, Some(bytes.clone()));
                Ok(Some(bytes))
            }
            Ok(None) => {
                RANGE_CACHE.publish(&key, None);
                Ok(None)
            }
            Err(e) => {
                RANGE_CACHE.publish(&key, None);
                Err(e)
            }
        }
    }
}

impl RangeRead for RemoteRange {
    fn read_range(
        &self,
        offset: u64,
        len: u64,
    ) -> core::result::Result<Vec<u8>, terrano_core::Error> {
        Ok(self.read_ranges(&[(offset, len)])?.remove(0))
    }

    /// misses fetch concurrently on the dedicated runtime. claims are
    /// held only while their fetches run, and waiting on another
    /// caller's in-flight fetch happens after every own claim has been
    /// published, so callers cannot deadlock on each other's claims
    fn read_ranges(
        &self,
        ranges: &[(u64, u64)],
    ) -> core::result::Result<Vec<Vec<u8>>, terrano_core::Error> {
        let mut out: Vec<Option<Vec<u8>>> = vec![None; ranges.len()];
        let mut mine = Vec::new();
        let mut theirs = Vec::new();
        for (i, &(offset, len)) in ranges.iter().enumerate() {
            let key = self.range_key(offset, len);
            match RANGE_CACHE.probe(&key) {
                Probe::Ready(bytes) => out[i] = Some((*bytes).clone()),
                Probe::Claimed => mine.push(i),
                Probe::InFlight => theirs.push(i),
            }
        }

        let mut first_err = None;
        if !mine.is_empty() {
            let fetched = FETCH_RT.block_on(futures::future::join_all(mine.iter().map(|&i| {
                let (offset, len) = ranges[i];
                async move { (i, fetch_range(self, offset, len).await) }
            })));
            for (i, result) in fetched {
                let (offset, len) = ranges[i];
                let key = self.range_key(offset, len);
                match result {
                    Ok(bytes) => {
                        let bytes = Arc::new(bytes);
                        RANGE_CACHE.publish(&key, Some(bytes.clone()));
                        out[i] = Some((*bytes).clone());
                    }
                    Err(e) => {
                        RANGE_CACHE.publish(&key, None);
                        first_err.get_or_insert(e);
                    }
                }
            }
        }
        if let Some(e) = first_err {
            return Err(e);
        }

        for i in theirs {
            let (offset, len) = ranges[i];
            let key = self.range_key(offset, len);
            out[i] = Some(match RANGE_CACHE.get_or_claim(&key) {
                Some(bytes) => (*bytes).clone(),
                // the fetch that was in flight failed, this caller takes over
                None => self.fetch_claimed(&key)?,
            });
        }

        Ok(out
            .into_iter()
            .map(|o| o.expect("every range resolved"))
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_range_request_to_a_server_that_never_answers_fails() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/dem.tif", listener.local_addr().unwrap());
        let (connected, first_connection) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let mut silent = vec![listener.accept().await.unwrap()];
            connected.send(()).unwrap();
            loop {
                silent.push(listener.accept().await.unwrap());
            }
        });
        let range = RemoteRange::new(url).unwrap();
        let two_minutes = std::time::Duration::from_secs(120);
        let fetching = tokio::time::timeout(two_minutes, fetch_range(&range, 0, 16));
        let pausing = async {
            first_connection.await.unwrap();
            // a paused tokio clock jumps to the next timer whenever every task waits
            tokio::time::pause();
        };
        let (fetched, ()) = tokio::join!(fetching, pausing);
        let error = fetched.expect("the range is still pending").unwrap_err();
        assert!(
            error.to_string().contains("range request failed"),
            "{error}"
        );
    }
}
