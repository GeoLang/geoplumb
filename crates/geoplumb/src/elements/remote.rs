use std::collections::HashMap;
use std::sync::{Arc, Condvar, LazyLock, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use object_store::aws::AmazonS3Builder;
use object_store::azure::MicrosoftAzureBuilder;
use object_store::gcp::GoogleCloudStorageBuilder;
use object_store::{
    BackoffConfig, GetOptions, GetRange, ObjectMeta, ObjectStore, ObjectStoreExt, RetryConfig,
};
use terrano_core::RangeRead;

use crate::elements::stac::parse_rfc3339;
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
    Http {
        pinned: Option<PinnedVersion>,
        token: Option<Arc<SasToken>>,
    },
    Store(StoreObject),
}

const SAS_TOKEN_RENEWAL_MARGIN_MS: i64 = 60_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SasTokenService {
    pub url: String,
    pub storage_host: String,
}

pub(crate) struct SasToken {
    service: SasTokenService,
    state: tokio::sync::Mutex<SasTokenState>,
}

#[derive(Default)]
struct SasTokenState {
    current: Option<IssuedSasToken>,
    last_failure: Option<SasTokenFailure>,
}

struct IssuedSasToken {
    query: String,
    expires_ms: i64,
}

struct SasTokenFailure {
    at: Instant,
    transient: bool,
    detail: String,
}

fn token_is_refused(status: reqwest::StatusCode) -> bool {
    // azure blob storage answers 409 to an unsigned request for a private file
    matches!(
        status,
        reqwest::StatusCode::UNAUTHORIZED
            | reqwest::StatusCode::FORBIDDEN
            | reqwest::StatusCode::CONFLICT
    )
}

impl SasToken {
    pub(crate) fn new(service: SasTokenService) -> SasToken {
        SasToken {
            service,
            state: tokio::sync::Mutex::default(),
        }
    }

    fn signs(&self, url: &str) -> bool {
        reqwest::Url::parse(url).is_ok_and(|url| url.authority() == self.service.storage_host)
    }

    async fn query(&self) -> core::result::Result<String, (bool, String)> {
        let waiting_since = Instant::now();
        let mut state = self.state.lock().await;
        let since_epoch = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("the clock is past 1970");
        let now_ms = since_epoch.as_millis() as i64;
        if let Some(issued) = &state.current
            && now_ms + SAS_TOKEN_RENEWAL_MARGIN_MS < issued.expires_ms
        {
            return Ok(issued.query.clone());
        }
        if let Some(failure) = &state.last_failure
            && failure.at >= waiting_since
        {
            return Err((failure.transient, failure.detail.clone()));
        }
        match self.issue().await {
            Ok(issued) => {
                let query = issued.query.clone();
                state.current = Some(issued);
                Ok(query)
            }
            Err((transient, detail)) => {
                state.last_failure = Some(SasTokenFailure {
                    at: Instant::now(),
                    transient,
                    detail: detail.clone(),
                });
                Err((transient, detail))
            }
        }
    }

    async fn issue(&self) -> core::result::Result<IssuedSasToken, (bool, String)> {
        let token_url = &self.service.url;
        let failed = |e: reqwest::Error| (true, format!("token request failed: {e}"));
        let response = FETCH_CLIENT.get(token_url).send().await.map_err(failed)?;
        let status = response.status();
        if token_is_refused(status) {
            return Err((
                false,
                format!(
                    "{token_url} refused a token: status {status}, the collection may require an account"
                ),
            ));
        }
        if !status.is_success() {
            return Err((
                is_transient(status),
                format!("{token_url}: token request failed: status {status}"),
            ));
        }
        let body = response.bytes().await.map_err(failed)?;
        let malformed = |detail: String| (false, format!("{token_url}: {detail}"));
        let body: serde_json::Value = serde_json::from_slice(&body)
            .map_err(|e| malformed(format!("the token response is not json: {e}")))?;
        let field = |name: &str| {
            body[name]
                .as_str()
                .ok_or_else(|| malformed(format!("the token response has no {name}")))
        };
        Ok(IssuedSasToken {
            query: field("token")?.to_string(),
            expires_ms: parse_rfc3339(field("msft:expiry")?)
                .map_err(|e| malformed(format!("msft:expiry: {e}")))?,
        })
    }
}

pub(crate) enum HeadAnswer<T> {
    Found(T),
    NotFound,
    Forbidden(String),
}

impl<T> HeadAnswer<T> {
    fn if_found(self) -> Result<Option<T>> {
        match self {
            HeadAnswer::Found(found) => Ok(Some(found)),
            HeadAnswer::NotFound => Ok(None),
            HeadAnswer::Forbidden(detail) => Err(Error::Source(detail)),
        }
    }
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

    async fn head(&self, url: &str) -> core::result::Result<HeadAnswer<ObjectMeta>, String> {
        match self.store.head(&self.path).await {
            Ok(meta) => Ok(HeadAnswer::Found(meta)),
            Err(object_store::Error::NotFound { .. }) => Ok(HeadAnswer::NotFound),
            Err(e @ object_store::Error::PermissionDenied { .. }) => {
                Ok(HeadAnswer::Forbidden(self.failure(url, e)))
            }
            Err(e) => Err(self.failure(url, e)),
        }
    }

    fn head_found(&self, url: &str) -> Result<ObjectMeta> {
        FETCH_RT
            .block_on(self.head(url))
            .map_err(Error::Source)?
            .if_found()?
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

    async fn fetch_object(
        &self,
        url: &str,
        max_bytes: u64,
    ) -> core::result::Result<Option<Vec<u8>>, String> {
        match self.store.get(&self.path).await {
            Ok(fetched) if fetched.meta.size > max_bytes => Err(over_the_limit(url, max_bytes)),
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
        // reqwest sends the url before a redirect, its token included, to the next host as Referer
        .referer(false)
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
        RemoteProtocol::Http { pinned, token } => {
            fetch_http_range(&range.url, pinned.as_ref(), token.as_deref(), offset, len).await
        }
        // object_store retries transient failures itself
        RemoteProtocol::Store(object) => object
            .fetch_range(&range.url, offset, len)
            .await
            .map_err(|detail| (false, detail)),
    }
}

fn is_transient(status: reqwest::StatusCode) -> bool {
    status.is_server_error() || status == reqwest::StatusCode::TOO_MANY_REQUESTS
}

async fn requested_url(
    url: &str,
    token: Option<&SasToken>,
) -> core::result::Result<String, (bool, String)> {
    let Some(token) = token else {
        return Ok(url.to_string());
    };
    let separator = if url.contains('?') { '&' } else { '?' };
    Ok(format!("{url}{separator}{}", token.query().await?))
}

fn token_refusal(
    url: &str,
    token: Option<&SasToken>,
    status: reqwest::StatusCode,
) -> Option<String> {
    token.filter(|_| token_is_refused(status)).map(|token| {
        format!(
            "{url} refused the token of {}: status {status}, the collection may require an account",
            token.service.url
        )
    })
}

fn over_the_limit(url: &str, max_bytes: u64) -> String {
    format!("{url} answers with more than the {max_bytes} bytes expected at most")
}

async fn body_up_to(
    mut response: reqwest::Response,
    url: &str,
    max_bytes: u64,
) -> core::result::Result<Vec<u8>, (bool, String)> {
    let mut body = Vec::new();
    while let Some(part) = response.chunk().await.map_err(|e| {
        let detail = e.without_url();
        (true, format!("body read failed: {detail} at {url}"))
    })? {
        if (body.len() + part.len()) as u64 > max_bytes {
            return Err((false, over_the_limit(url, max_bytes)));
        }
        body.extend_from_slice(&part);
    }
    Ok(body)
}

async fn fetch_http_range(
    url: &str,
    pinned: Option<&PinnedVersion>,
    token: Option<&SasToken>,
    offset: u64,
    len: u64,
) -> core::result::Result<Vec<u8>, (bool, String)> {
    let end = offset + len - 1;
    let mut request = FETCH_CLIENT
        .get(requested_url(url, token).await?)
        .header(reqwest::header::RANGE, format!("bytes={offset}-{end}"));
    if let Some(pinned) = pinned {
        request = request.header(&pinned.request_header, &pinned.value);
    }
    let resp = request.send().await.map_err(|e| {
        // a reqwest error includes the url, which has the token in it
        let detail = e.without_url();
        (true, format!("range request failed: {detail} at {url}"))
    })?;
    let status = resp.status();
    if status == reqwest::StatusCode::PRECONDITION_FAILED {
        return Err((
            false,
            format!("{url} changed since it was opened (status {status})"),
        ));
    }
    if let Some(refusal) = token_refusal(url, token, status) {
        return Err((false, refusal));
    }
    if status.is_client_error() || status.is_server_error() {
        return Err((
            is_transient(status),
            format!("range request failed: status {status}"),
        ));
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
    let bytes = body_up_to(resp, url, len).await?;
    if bytes.len() as u64 != len {
        return Err((
            true,
            format!("range returned {} bytes, wanted {len}", bytes.len()),
        ));
    }
    Ok(bytes)
}

async fn fetch_object_once(
    range: &RemoteRange,
    max_bytes: u64,
) -> core::result::Result<Option<Vec<u8>>, (bool, String)> {
    let url = &range.url;
    let token = match &range.protocol {
        RemoteProtocol::Http { token, .. } => token.as_deref(),
        RemoteProtocol::Store(object) => {
            return object
                .fetch_object(url, max_bytes)
                .await
                .map_err(|detail| (false, detail));
        }
    };
    let resp = FETCH_CLIENT
        .get(requested_url(url, token).await?)
        .send()
        .await
        .map_err(|e| {
            let detail = e.without_url();
            (true, format!("request failed: {detail} at {url}"))
        })?;
    let status = resp.status();
    if status == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if let Some(refusal) = token_refusal(url, token, status) {
        return Err((false, refusal));
    }
    if status.is_client_error() || status.is_server_error() {
        return Err((
            is_transient(status),
            format!("request failed: status {status}"),
        ));
    }
    body_up_to(resp, url, max_bytes).await.map(Some)
}

async fn retried<T, F, Attempt>(attempt: F) -> core::result::Result<T, String>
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
                    return Err(detail);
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
    retried(|| fetch_once(range, offset, len))
        .await
        .map_err(terrano_core::Error::Format)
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

async fn head_once(
    url: &str,
    token: Option<&SasToken>,
) -> core::result::Result<HeadAnswer<reqwest::header::HeaderMap>, (bool, String)> {
    let requested = requested_url(url, token)
        .await
        .map_err(|(transient, detail)| (transient, format!("{url}: {detail}")))?;
    let resp = FETCH_CLIENT.head(requested).send().await.map_err(|e| {
        let detail = e.without_url();
        (true, format!("{url}: head request failed: {detail}"))
    })?;
    let status = resp.status();
    if status == reqwest::StatusCode::NOT_FOUND {
        return Ok(HeadAnswer::NotFound);
    }
    let refusal = token_refusal(url, token, status);
    let failure = || format!("{url}: head request failed: status {status}");
    if status == reqwest::StatusCode::FORBIDDEN {
        return Ok(HeadAnswer::Forbidden(refusal.unwrap_or_else(failure)));
    }
    if let Some(refusal) = refusal {
        return Err((false, refusal));
    }
    if !status.is_success() {
        return Err((is_transient(status), failure()));
    }
    Ok(HeadAnswer::Found(resp.headers().clone()))
}

fn head_answer(
    url: &str,
    token: Option<&SasToken>,
) -> Result<HeadAnswer<reqwest::header::HeaderMap>> {
    FETCH_RT
        .block_on(retried(|| head_once(url, token)))
        .map_err(Error::Source)
}

fn head_headers(url: &str, token: Option<&SasToken>) -> Result<reqwest::header::HeaderMap> {
    head_answer(url, token)?.if_found()?.ok_or_else(|| {
        Error::Source(format!(
            "{url}: head request failed: status {}",
            reqwest::StatusCode::NOT_FOUND
        ))
    })
}

fn http_pin(url: &str, token: Option<&SasToken>) -> Result<PinnedVersion> {
    let headers = head_headers(url, token)?;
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
            None => RemoteProtocol::Http {
                pinned: None,
                token: None,
            },
        };
        Ok(RemoteRange { url, protocol })
    }

    pub(crate) fn with_token(url: impl Into<String>, token: Option<Arc<SasToken>>) -> Result<Self> {
        let mut range = RemoteRange::new(url)?;
        if let RemoteProtocol::Http { token: signing, .. } = &mut range.protocol {
            *signing = token.filter(|token| token.signs(&range.url));
        }
        Ok(range)
    }

    pub fn pinned(url: impl Into<String>) -> Result<Self> {
        RemoteRange::new(url)?.at_current_version()
    }

    pub(crate) fn at_current_version(self) -> Result<Self> {
        let RemoteRange { url, protocol } = self;
        let protocol = match protocol {
            RemoteProtocol::Http { token, .. } => RemoteProtocol::Http {
                pinned: Some(http_pin(&url, token.as_deref())?),
                token,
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
            RemoteProtocol::Http { pinned: None, .. }
            | RemoteProtocol::Store(StoreObject { pinned: None, .. }) => None,
            RemoteProtocol::Http {
                pinned: Some(pinned),
                ..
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
            RemoteProtocol::Http { token, .. } => head_headers(&self.url, token.as_deref())?,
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
        self.head_length()?.if_found()
    }

    pub(crate) fn head_length(&self) -> Result<HeadAnswer<u64>> {
        let token = match &self.protocol {
            RemoteProtocol::Http { token, .. } => token.as_deref(),
            RemoteProtocol::Store(object) => {
                let answer = FETCH_RT
                    .block_on(object.head(&self.url))
                    .map_err(Error::Source)?;
                return Ok(match answer {
                    HeadAnswer::Found(meta) => HeadAnswer::Found(meta.size),
                    HeadAnswer::NotFound => HeadAnswer::NotFound,
                    HeadAnswer::Forbidden(detail) => HeadAnswer::Forbidden(detail),
                });
            }
        };
        let headers = match head_answer(&self.url, token)? {
            HeadAnswer::Found(headers) => headers,
            HeadAnswer::NotFound => return Ok(HeadAnswer::NotFound),
            HeadAnswer::Forbidden(detail) => return Ok(HeadAnswer::Forbidden(detail)),
        };
        let named = |detail: &str| Error::Source(format!("{}: {detail}", self.url));
        // reqwest's content_length() measures the empty HEAD body, not this header
        headers
            .get(reqwest::header::CONTENT_LENGTH)
            .ok_or_else(|| named("head response has no content length"))?
            .to_str()
            .ok()
            .and_then(|length| length.parse().ok())
            .map(HeadAnswer::Found)
            .ok_or_else(|| named("head response content length is not a byte count"))
    }

    pub(crate) fn read_object(
        &self,
        max_bytes: u64,
    ) -> core::result::Result<Option<Arc<Vec<u8>>>, terrano_core::Error> {
        // whole objects share the range cache under a length no byte range has
        let key = (self.url.clone(), 0, u64::MAX);
        if let Some(bytes) = RANGE_CACHE.get_or_claim(&key) {
            return Ok(Some(bytes));
        }
        match FETCH_RT.block_on(retried(|| fetch_object_once(self, max_bytes))) {
            Ok(Some(bytes)) => {
                let bytes = Arc::new(bytes);
                RANGE_CACHE.publish(&key, Some(bytes.clone()));
                Ok(Some(bytes))
            }
            Ok(None) => {
                RANGE_CACHE.publish(&key, None);
                Ok(None)
            }
            Err(detail) => {
                RANGE_CACHE.publish(&key, None);
                Err(terrano_core::Error::Format(detail))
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
    use futures::StreamExt;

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

    #[tokio::test]
    async fn requests_waiting_on_a_failing_token_url_share_its_failure() {
        let requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = requests.clone();
        let app = axum::Router::new().fallback(move || {
            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async { axum::http::StatusCode::INTERNAL_SERVER_ERROR }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let token = SasToken::new(SasTokenService {
            url: format!("http://{address}/token"),
            storage_host: address.to_string(),
        });
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let failures = futures::future::join_all((0..8).map(|_| token.query())).await;
        for failure in failures {
            let (transient, detail) = failure.unwrap_err();
            assert!(transient);
            assert!(detail.contains("status 500"), "{detail}");
        }
        assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_redirect_to_another_host_leaves_the_token_out() {
        use axum::routing::get;
        let received = Arc::new(Mutex::new(Vec::new()));
        let recorded = received.clone();
        let other = axum::Router::new().fallback(
            move |uri: axum::http::Uri, headers: axum::http::HeaderMap| {
                let request = format!("{uri} {headers:?}");
                recorded.lock().unwrap().push(request);
                async { axum::http::StatusCode::NOT_FOUND }
            },
        );
        let target = hosted(other).await.url;
        let token = r#"{"token": "sig=secret", "msft:expiry": "2100-01-01T00:00:00Z"}"#;
        let app = axum::Router::new()
            .route("/token", get(move || async move { token }))
            .fallback(move || async move { axum::response::Redirect::temporary(&target) });
        let url = hosted(app).await.url;
        let storage_host = reqwest::Url::parse(&url).unwrap().authority().to_string();
        let token = SasToken::new(SasTokenService {
            url: format!("http://{storage_host}/token"),
            storage_host,
        });
        let range = RemoteRange::with_token(url, Some(Arc::new(token))).unwrap();
        fetch_range(&range, 0, 16).await.unwrap_err();
        let received = received.lock().unwrap();
        assert!(!received.is_empty());
        assert!(
            received.iter().all(|request| !request.contains("secret")),
            "{received:?}"
        );
    }

    async fn hosted(app: axum::Router) -> RemoteRange {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/file.xml", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        RemoteRange::new(url).unwrap()
    }

    #[tokio::test]
    async fn a_body_longer_than_the_limit_is_an_error() {
        let app = axum::Router::new().fallback(|| async {
            let parts = futures::stream::repeat(vec![b'x'; 1024]).take(16);
            axum::body::Body::from_stream(parts.map(Ok::<_, std::io::Error>))
        });
        let range = hosted(app).await;
        let (transient, detail) = fetch_object_once(&range, 4096).await.unwrap_err();
        assert!(!transient);
        assert!(detail.contains("more than the 4096 bytes"), "{detail}");
    }

    #[tokio::test]
    async fn a_body_that_ends_before_its_content_length_is_an_error() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/file.xml", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (mut connection, _) = listener.accept().await.unwrap();
            let received = connection.read(&mut [0; 4096]).await.unwrap();
            assert!(received > 0);
            let cut = b"HTTP/1.1 200 OK\r\ncontent-length: 100\r\n\r\n<product>";
            connection.write_all(cut).await.unwrap();
        });
        let range = RemoteRange::new(url).unwrap();
        let (transient, detail) = fetch_object_once(&range, 4096).await.unwrap_err();
        assert!(transient);
        assert!(detail.contains("body read failed"), "{detail}");
    }

    #[test]
    fn an_s3_object_answered_403_is_forbidden_and_not_missing() {
        let forbidden =
            axum::Router::new().fallback(|| async { axum::http::StatusCode::FORBIDDEN });
        let address = FETCH_RT.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            tokio::spawn(async move { axum::serve(listener, forbidden).await.unwrap() });
            address
        });
        let store = AmazonS3Builder::new()
            .with_bucket_name("products")
            .with_endpoint(format!("http://{address}"))
            .with_allow_http(true)
            .with_skip_signature(true)
            .build()
            .unwrap();
        let range = RemoteRange {
            url: "s3://products/annotation/iw-vv.xml".into(),
            protocol: RemoteProtocol::Store(StoreObject {
                store: Arc::new(store),
                path: "annotation/iw-vv.xml".into(),
                pinned: None,
                signed_s3: false,
            }),
        };
        assert!(matches!(
            range.head_length().unwrap(),
            HeadAnswer::Forbidden(_)
        ));
        assert!(range.length_if_found().is_err());
    }

    #[tokio::test]
    async fn a_head_request_answered_503_once_is_sent_again() {
        let requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let app = axum::Router::new().fallback(move || {
            let first = requests.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0;
            async move {
                match first {
                    true => axum::http::StatusCode::SERVICE_UNAVAILABLE,
                    false => axum::http::StatusCode::OK,
                }
            }
        });
        let range = hosted(app).await;
        let found = tokio::task::spawn_blocking(move || range.length_if_found());
        assert_eq!(found.await.unwrap().unwrap(), Some(0));
    }
}
