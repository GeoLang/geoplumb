use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};

pub struct HostedDirectory {
    pub files: HashMap<String, Vec<u8>>,
    pub signed: bool,
    pub issued_tokens: AtomicUsize,
    pub sent_bytes: Mutex<HashMap<String, usize>>,
    pub etag: Mutex<&'static str>,
    pub missing_file_status: Mutex<StatusCode>,
}

impl HostedDirectory {
    pub fn new(files: HashMap<String, Vec<u8>>, signed: bool) -> Arc<HostedDirectory> {
        Arc::new(HostedDirectory {
            files,
            signed,
            issued_tokens: AtomicUsize::new(0),
            sent_bytes: Mutex::default(),
            etag: Mutex::new("\"first\""),
            missing_file_status: Mutex::new(StatusCode::NOT_FOUND),
        })
    }
}

async fn issue_token(State(hosted): State<Arc<HostedDirectory>>) -> String {
    hosted.issued_tokens.fetch_add(1, Ordering::SeqCst);
    r#"{"token": "sig=secret", "msft:expiry": "2100-01-01T00:00:00Z"}"#.to_string()
}

async fn serve_file(
    State(hosted): State<Arc<HostedDirectory>>,
    Path(name): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    method: axum::http::Method,
    headers: HeaderMap,
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let mut sent = HeaderMap::new();
    if hosted.signed && query.get("sig").map(String::as_str) != Some("secret") {
        return (StatusCode::CONFLICT, sent, Vec::new());
    }
    let Some(bytes) = hosted.files.get(&name) else {
        return (
            *hosted.missing_file_status.lock().unwrap(),
            sent,
            Vec::new(),
        );
    };
    let etag = *hosted.etag.lock().unwrap();
    sent.insert(header::ETAG, HeaderValue::from_static(etag));
    let range = headers.get(header::RANGE).map(|range| {
        let (start, end) = range
            .to_str()
            .unwrap()
            .trim_start_matches("bytes=")
            .split_once('-')
            .unwrap();
        let end: usize = end.parse().unwrap();
        start.parse::<usize>().unwrap()..=end.min(bytes.len() - 1)
    });
    let (status, body) = match range {
        None => (StatusCode::OK, bytes.clone()),
        Some(range) => {
            let content_range = format!("bytes {}-{}/{}", range.start(), range.end(), bytes.len());
            sent.insert(
                header::CONTENT_RANGE,
                HeaderValue::from_str(&content_range).unwrap(),
            );
            (StatusCode::PARTIAL_CONTENT, bytes[range].to_vec())
        }
    };
    if method == axum::http::Method::GET {
        *hosted.sent_bytes.lock().unwrap().entry(name).or_default() += body.len();
    }
    (status, sent, body)
}

pub async fn host_directory(hosted: Arc<HostedDirectory>) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let app = axum::Router::new()
        .route("/files/{*name}", axum::routing::get(serve_file))
        .route("/token", axum::routing::get(issue_token))
        .route(
            "/refused",
            axum::routing::get(|| async { StatusCode::FORBIDDEN }),
        )
        .with_state(hosted);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}
