use std::io::Write;

use projicio_core::iso19111;
use serde::Deserialize;
use serde_json::{Value, json};
use topoi_core::geojson::{Feature, FeatureCollection, FeatureGeometry, write_geojson};
use topoi_core::{Coord, MultiPolygon, Polygon, Ring};

use super::vector::geometry_envelope;
use crate::caps::Crs;
use crate::chunk::VectorFeature;
use crate::error::{Error, Result};

#[derive(Deserialize)]
struct CrsMember {
    crs: Option<Value>,
}

pub fn geojson_crs(json: &str) -> Result<Crs> {
    let source_error = |message: String| Error::Source(format!("geojson crs member: {message}"));
    let member: CrsMember = serde_json::from_str(json).map_err(|e| source_error(e.to_string()))?;
    // rfc 7946 puts geojson coordinates without a crs member in lon/lat
    let Some(member) = member.crs else {
        return Ok(Crs::wgs84());
    };
    let name = member["properties"]["name"]
        .as_str()
        .ok_or_else(|| source_error(format!("{member} names no crs")))?;
    let named =
        iso19111::Crs::from_user_input(name).map_err(|e| source_error(format!("{name:?}: {e}")))?;
    let is_crs84 = named
        .identifiers()
        .iter()
        .any(|identifier| identifier.code_space == "OGC" && identifier.code == "CRS84");
    // gdal's OGRGeoJSONReadSpatialReference reads CRS84 as EPSG:4326
    if is_crs84 {
        return Ok(Crs::wgs84());
    }
    Crs::from_projicio(&named)
}

fn write_collection(
    out: &mut impl Write,
    members: &str,
    features: Vec<VectorFeature>,
) -> std::io::Result<()> {
    let collection = FeatureCollection {
        features: features
            .into_iter()
            .map(|feature| Feature {
                id: None,
                geometry: Some(feature.geometry),
                properties: feature.properties,
            })
            .collect(),
    };
    let text = write_geojson(&collection);
    let type_member = r#"{"type":"FeatureCollection","#;
    let features_member = text
        .strip_prefix(type_member)
        .expect("topoi writes the type member first");
    out.write_all(type_member.as_bytes())?;
    out.write_all(members.as_bytes())?;
    out.write_all(features_member.as_bytes())
}

pub fn write_geojson_layer(
    out: &mut impl Write,
    layer: &str,
    features: Vec<VectorFeature>,
    crs: &Crs,
) -> Result<()> {
    let write_error = |message: String| Error::Write(format!("geojson layer {layer}: {message}"));
    let urn = match crs.epsg() {
        // gdal's ICreateLayer names EPSG:4326 as CRS84, whose axis order is lon/lat
        Some(4326) => "urn:ogc:def:crs:OGC:1.3:CRS84".to_string(),
        Some(code) => format!("urn:ogc:def:crs:EPSG::{code}"),
        None => {
            return Err(write_error(format!(
                "{crs} has no EPSG code to name in the crs member"
            )));
        }
    };
    let members = format!(
        r#""name":{},"crs":{},"#,
        json!(layer),
        json!({"type": "name", "properties": {"name": urn}})
    );
    write_collection(out, &members, features).map_err(|e| write_error(e.to_string()))
}

fn right_hand_polygon(polygon: &Polygon) -> Polygon {
    let wound = |ring: &Ring, counterclockwise: bool| {
        let mut coords: Vec<Coord> = ring.coords().to_vec();
        if ring.is_ccw() != counterclockwise {
            coords.reverse();
        }
        Ring::new(coords)
    };
    Polygon::new(
        wound(polygon.exterior(), true),
        polygon
            .interiors()
            .iter()
            .map(|hole| wound(hole, false))
            .collect(),
    )
}

fn right_hand_geometry(geometry: FeatureGeometry) -> FeatureGeometry {
    match geometry {
        FeatureGeometry::Polygon(polygon) => FeatureGeometry::Polygon(right_hand_polygon(&polygon)),
        FeatureGeometry::MultiPolygon(polygons) => FeatureGeometry::MultiPolygon(
            MultiPolygon::new(polygons.polygons().iter().map(right_hand_polygon).collect()),
        ),
        FeatureGeometry::GeometryCollection(members) => FeatureGeometry::GeometryCollection(
            members.into_iter().map(right_hand_geometry).collect(),
        ),
        other => other,
    }
}

pub fn write_rfc7946_layer(
    out: &mut impl Write,
    layer: &str,
    features: Vec<VectorFeature>,
) -> Result<()> {
    let write_error = |message: String| Error::Write(format!("geojson layer {layer}: {message}"));
    let features = features
        .into_iter()
        .map(|feature| {
            let envelope = geometry_envelope(&feature.geometry);
            let on_earth = envelope.min_x >= -180.0
                && envelope.max_x <= 180.0
                && envelope.min_y >= -90.0
                && envelope.max_y <= 90.0;
            if !on_earth {
                return Err(write_error(format!(
                    "feature {} reaches outside -180 to 180 and -90 to 90 degrees",
                    feature.id
                )));
            }
            Ok(VectorFeature {
                geometry: right_hand_geometry(feature.geometry),
                ..feature
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let members = format!(r#""name":{},"#, json!(layer));
    write_collection(out, &members, features).map_err(|e| write_error(e.to_string()))
}
