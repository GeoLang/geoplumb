use std::sync::{Arc, RwLock};

use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};

pub struct HostedFile {
    pub bytes: Vec<u8>,
    pub etag: String,
    pub honors_if_match: bool,
}

async fn serve_hosted_file(
    State(hosted): State<Arc<RwLock<HostedFile>>>,
    headers: HeaderMap,
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let hosted = hosted.read().unwrap();
    let mut sent = HeaderMap::new();
    sent.insert(header::ETAG, HeaderValue::from_str(&hosted.etag).unwrap());
    let etag_differs = headers
        .get(header::IF_MATCH)
        .is_some_and(|tag| tag != hosted.etag.as_str());
    if hosted.honors_if_match && etag_differs {
        return (StatusCode::PRECONDITION_FAILED, sent, Vec::new());
    }
    let Some(range) = headers.get(header::RANGE) else {
        return (StatusCode::OK, sent, hosted.bytes.clone());
    };
    let (start, end) = range
        .to_str()
        .unwrap()
        .trim_start_matches("bytes=")
        .split_once('-')
        .unwrap();
    let (start, end): (usize, usize) = (start.parse().unwrap(), end.parse().unwrap());
    let end = end.min(hosted.bytes.len() - 1);
    let content_range = format!("bytes {start}-{end}/{}", hosted.bytes.len());
    sent.insert(
        header::CONTENT_RANGE,
        HeaderValue::from_str(&content_range).unwrap(),
    );
    (
        StatusCode::PARTIAL_CONTENT,
        sent,
        hosted.bytes[start..=end].to_vec(),
    )
}

pub async fn host(file: Arc<RwLock<HostedFile>>) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/file.tif", listener.local_addr().unwrap());
    let app = axum::Router::new()
        .route("/file.tif", axum::routing::get(serve_hosted_file))
        .with_state(file);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}
