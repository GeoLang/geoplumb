use std::sync::{Arc, Mutex};

use axum::extract::{RawQuery, State};
use axum::http::StatusCode;
use axum::routing::get;
use geoplumb::caps::ValueKind;
use geoplumb::element::Source;
use geoplumb::elements::{WcsCoverage, WcsSrc};
use geoplumb::{Bbox, RasterChunk, WindowReq};
use terrano_core::{
    BandedRaster, GeoKeyDirectory, GeoTiffMetadata, Raster, SampleFormat, write_geotiff_bands,
};

const COLUMNS: usize = 1200;
const ROWS: usize = 800;
const LEFT: f64 = 500_000.0;
const TOP: f64 = 5_200_000.0;
const CELL: f64 = 10.0;

fn stored_value(column: usize, row: usize) -> f64 {
    ((column + 3 * row) % 1000) as f64
}

#[derive(Clone)]
struct Server {
    scales: bool,
    describes_origin: bool,
    answers_whole_tiff: bool,
    requests: Arc<Mutex<Vec<String>>>,
}

impl Server {
    fn new() -> Server {
        Server {
            scales: true,
            describes_origin: true,
            answers_whole_tiff: false,
            requests: Arc::default(),
        }
    }

    fn capabilities(&self) -> String {
        let profile = match self.scales {
            true => {
                "<ows:Profile>http://www.opengis.net/spec/WCS_service-extension_scaling/1.0/conf/scaling</ows:Profile>"
            }
            false => "",
        };
        format!(
            r#"<wcs:Capabilities version="2.0.1" xmlns:wcs="w" xmlns:ows="o"><ows:ServiceIdentification>{profile}</ows:ServiceIdentification></wcs:Capabilities>"#
        )
    }

    fn description(&self) -> String {
        let (right, bottom) = (LEFT + COLUMNS as f64 * CELL, TOP - ROWS as f64 * CELL);
        let placed = match self.describes_origin {
            true => format!(
                "<gml:axisLabels>i j</gml:axisLabels><gml:origin><gml:Point><gml:pos>{} {}</gml:pos></gml:Point></gml:origin><gml:offsetVector>{CELL} 0</gml:offsetVector><gml:offsetVector>0 -{CELL}</gml:offsetVector>",
                LEFT + CELL / 2.0,
                TOP - CELL / 2.0
            ),
            false => String::new(),
        };
        format!(
            r#"<wcs:CoverageDescriptions xmlns:wcs="w" xmlns:gml="g" xmlns:swe="s"><wcs:CoverageDescription>
<gml:boundedBy><gml:Envelope srsName="http://www.opengis.net/def/crs/EPSG/0/32632" axisLabels="E N"><gml:lowerCorner>{LEFT} {bottom}</gml:lowerCorner><gml:upperCorner>{right} {TOP}</gml:upperCorner></gml:Envelope></gml:boundedBy>
<gml:domainSet><gml:RectifiedGrid><gml:limits><gml:GridEnvelope><gml:low>0 0</gml:low><gml:high>{} {}</gml:high></gml:GridEnvelope></gml:limits>{placed}</gml:RectifiedGrid></gml:domainSet>
<gml:rangeType><swe:DataRecord><swe:field name="height"><swe:Quantity><swe:nilValues><swe:NilValues><swe:nilValue>999</swe:nilValue></swe:NilValues></swe:nilValues></swe:Quantity></swe:field></swe:DataRecord></gml:rangeType>
</wcs:CoverageDescription></wcs:CoverageDescriptions>"#,
            COLUMNS - 1,
            ROWS - 1
        )
    }

    fn coverage(&self, query: &str) -> Vec<u8> {
        let interval = |label: &str| -> (f64, f64) {
            let start = query.find(&format!("SUBSET={label}(")).unwrap() + label.len() + 8;
            let end = start + query[start..].find(')').unwrap();
            let (low, high) = query[start..end].split_once(',').unwrap();
            (low.parse().unwrap(), high.parse().unwrap())
        };
        let ((west, east), (south, north)) = (interval("E"), interval("N"));
        let scaled = query.find("SCALESIZE=i(").map(|at| {
            let sizes = &query[at + "SCALESIZE=i(".len()..];
            let (columns, rest) = sizes.split_once("),j(").unwrap();
            let rows = rest.split_once(')').unwrap().0;
            (
                columns.parse::<usize>().unwrap(),
                rows.parse::<usize>().unwrap(),
            )
        });
        let native = (
            ((east - west) / CELL).round() as usize,
            ((north - south) / CELL).round() as usize,
        );
        let (columns, rows) = match (scaled, self.answers_whole_tiff) {
            (_, true) => (COLUMNS, ROWS),
            (Some(size), false) => size,
            (None, false) => native,
        };
        let (width, height) = (
            (east - west) / columns as f64,
            (north - south) / rows as f64,
        );
        let mut values = Vec::with_capacity(columns * rows);
        for row in 0..rows {
            for column in 0..columns {
                let x = west + (column as f64 + 0.5) * width;
                let y = north - (row as f64 + 0.5) * height;
                values.push(stored_value(
                    ((x - LEFT) / CELL) as usize,
                    ((TOP - y) / CELL) as usize,
                ));
            }
        }
        let meta = GeoTiffMetadata {
            origin_x: west,
            origin_y: north,
            pixel_width: width,
            pixel_height: height,
            geo_keys: GeoKeyDirectory::projected(32632),
        };
        let raster = Raster::from_vec(columns, rows, values, width, f64::NAN).unwrap();
        let mut bytes = Vec::new();
        write_geotiff_bands(
            &BandedRaster::new(vec![raster]).unwrap(),
            &meta,
            SampleFormat::U16,
            &mut bytes,
        )
        .unwrap();
        bytes
    }

    async fn open(&self) -> geoplumb::Result<WcsSrc> {
        let app = axum::Router::new()
            .route("/wcs", get(answer))
            .with_state(self.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        tokio::task::spawn_blocking(move || {
            WcsSrc::open(&WcsCoverage {
                url: format!("http://{address}/wcs"),
                coverage: "dem".into(),
                nodata: None,
                value_kind: ValueKind::Continuous,
            })
        })
        .await
        .unwrap()
    }
}

async fn answer(State(server): State<Server>, RawQuery(query): RawQuery) -> (StatusCode, Vec<u8>) {
    let query = query
        .unwrap()
        .replace("%28", "(")
        .replace("%29", ")")
        .replace("%2C", ",");
    server.requests.lock().unwrap().push(query.clone());
    let body = if query.contains("REQUEST=GetCapabilities") {
        server.capabilities().into_bytes()
    } else if query.contains("REQUEST=DescribeCoverage") {
        server.description().into_bytes()
    } else {
        server.coverage(&query)
    };
    (StatusCode::OK, body)
}

fn window(first_column: i64, first_row: i64, side: usize, resolution: f64) -> WindowReq {
    let (left, top) = (
        LEFT + first_column as f64 * CELL,
        TOP - first_row as f64 * CELL,
    );
    let length = side as f64 * resolution;
    WindowReq {
        bbox: Bbox::new(left, top - length, left + length, top),
        resolution,
        time: None,
    }
}

async fn read(source: &WcsSrc, request: &WindowReq) -> geoplumb::Result<RasterChunk> {
    source.read(request).await?.into_raster()
}

fn values(chunk: &RasterChunk) -> Vec<f64> {
    let band = chunk.bands.band(0).unwrap().to_raster().unwrap();
    band.data().to_vec()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_window_is_one_request_for_its_cells_and_is_nodata_past_the_coverage() {
    for describes_origin in [true, false] {
        let server = Server {
            describes_origin,
            scales: describes_origin,
            ..Server::new()
        };
        let source = server.open().await.unwrap();
        let bottom = TOP - ROWS as f64 * CELL;
        let right = LEFT + COLUMNS as f64 * CELL;
        assert_eq!(source.extent(), Some(Bbox::new(LEFT, bottom, right, TOP)));
        server.requests.lock().unwrap().clear();
        let first_column = COLUMNS as i64 - 6;
        let chunk = read(&source, &window(first_column, 20, 10, CELL))
            .await
            .unwrap();
        let expected: Vec<f64> = (0..100)
            .map(|cell| (first_column as usize + cell % 10, 20 + cell / 10))
            .map(|(column, row)| match column < COLUMNS {
                true => stored_value(column, row),
                false => f64::NAN,
            })
            .map(|value| if value == 999.0 { f64::NAN } else { value })
            .collect();
        for (found, expected) in values(&chunk).iter().zip(&expected) {
            assert!(found == expected || (found.is_nan() && expected.is_nan()));
        }
        let requests = server.requests.lock().unwrap().clone();
        assert_eq!(requests.len(), 1);
        assert!(
            requests[0].contains(&format!(
                "SUBSET=E({},{right})",
                LEFT + first_column as f64 * CELL
            )),
            "{requests:?}"
        );
        assert!(!requests[0].contains("SCALESIZE"));

        let outside = read(&source, &window(5000, 0, 4, CELL)).await.unwrap();
        assert!(values(&outside).iter().all(|value| value.is_nan()));
        assert_eq!(server.requests.lock().unwrap().len(), 1);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_zoomed_out_window_is_scaled_by_a_server_that_can_and_averaged_from_one_that_cannot() {
    let request = window(0, 0, 100, 4.0 * CELL);
    let server = Server::new();
    let source = server.open().await.unwrap();
    let chunk = read(&source, &request).await.unwrap();
    let last = server.requests.lock().unwrap().last().unwrap().clone();
    assert!(last.contains("SCALESIZE=i(100),j(100)"), "{last}");
    assert_eq!(values(&chunk)[1], stored_value(6, 2));

    let server = Server {
        scales: false,
        ..Server::new()
    };
    let source = server.open().await.unwrap();
    let chunk = read(&source, &request).await.unwrap();
    let last = server.requests.lock().unwrap().last().unwrap().clone();
    assert!(!last.contains("SCALESIZE"), "{last}");
    let block = (0..16).map(|cell| stored_value(4 + cell % 4, cell / 4));
    assert_eq!(values(&chunk)[1], block.sum::<f64>() / 16.0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_answer_larger_than_the_window_is_refused() {
    let server = Server {
        answers_whole_tiff: true,
        ..Server::new()
    };
    let error = server.open().await.err().unwrap().to_string();
    assert!(error.contains("1200 x 800 cells"), "{error}");
}
