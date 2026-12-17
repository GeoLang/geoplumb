use std::collections::BTreeSet;
use std::ops::RangeInclusive;

use topoi_core::geojson::{FeatureCollection, FeatureGeometry};

use crate::caps::Crs;
use crate::chunk::RasterChunk;
use crate::elements::reproject::project_geometry;
use crate::elements::vector::geometry_envelope;
use crate::engine::Engine;
use crate::error::{Error, Result};
use crate::graph::NodeId;
use crate::window::{Bbox, ChunkKey, TimeInterval, WindowReq};
use crate::zonal::zone_labels;

#[derive(Debug)]
pub struct Label {
    pub geometry: FeatureGeometry,
    pub class: i32,
}

pub fn labels_from_features(
    collection: &FeatureCollection,
    property: &str,
    class_codes: RangeInclusive<i32>,
    from: &Crs,
    to: &Crs,
) -> Result<Vec<Label>> {
    if collection.features.is_empty() {
        return Err(Error::Labels("the label file holds no features".into()));
    }
    let transform = projicio_core::Transform::new(&from.transform_input(), &to.transform_input())
        .map_err(|e| Error::Projection(e.to_string()))?;
    let mut labels = Vec::with_capacity(collection.features.len());
    for (index, feature) in collection.features.iter().enumerate() {
        let named = |message: String| Error::Labels(format!("label feature {index}: {message}"));
        let geometry = match &feature.geometry {
            Some(
                geometry @ (FeatureGeometry::Point(_)
                | FeatureGeometry::MultiPoint(_)
                | FeatureGeometry::Polygon(_)
                | FeatureGeometry::MultiPolygon(_)),
            ) => geometry,
            Some(_) => return Err(named("labels are points or polygons".into())),
            None => return Err(named("has no geometry".into())),
        };
        let value = feature
            .properties
            .get(property)
            .ok_or_else(|| named(format!("has no {property} property")))?;
        let class = value
            .as_i64()
            .and_then(|code| i32::try_from(code).ok())
            .filter(|code| class_codes.contains(code))
            .ok_or_else(|| {
                named(format!(
                    "{property} = {value} is not a class code from {} to {}",
                    class_codes.start(),
                    class_codes.end()
                ))
            })?;
        labels.push(Label {
            geometry: project_geometry(geometry, &transform)?,
            class,
        });
    }
    Ok(labels)
}

pub(crate) async fn for_each_labelled_chunk(
    engine: &Engine,
    node: NodeId,
    labels: &[Label],
    time: Option<TimeInterval>,
    mut per_chunk: impl FnMut(&RasterChunk, Vec<f64>) -> Result<()>,
) -> Result<()> {
    let grid = *engine.grid(node);
    let resolution = grid.base_resolution;
    let envelopes: Vec<Bbox> = labels
        .iter()
        .map(|label| {
            let envelope = geometry_envelope(&label.geometry);
            Bbox::new(
                envelope.min_x,
                envelope.min_y,
                envelope.max_x,
                envelope.max_y,
            )
            .expand(resolution)
        })
        .collect();
    let keys: BTreeSet<ChunkKey> = envelopes
        .iter()
        .flat_map(|envelope| grid.cover(envelope, 0))
        .collect();
    for key in keys {
        let bbox = grid.chunk_bbox(key);
        let shapes: Vec<(FeatureGeometry, f64)> = labels
            .iter()
            .zip(&envelopes)
            .filter(|(_, envelope)| envelope.intersects(&bbox))
            .map(|(label, _)| (label.geometry.clone(), f64::from(label.class)))
            .collect();
        let request = WindowReq {
            bbox,
            resolution,
            time,
        };
        let chunk = engine.pull(node, request).await?;
        let tile = chunk.raster()?.cropped_to_extent(engine.data_bounds(node));
        if tile.width() > 0 && tile.height() > 0 {
            per_chunk(&tile, zone_labels(&shapes, &tile))?;
        }
    }
    Ok(())
}
