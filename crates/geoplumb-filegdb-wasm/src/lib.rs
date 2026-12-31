mod geojson;

use geoplumb_filegdb::{Geodatabase, GeodatabaseFiles, LARGEST_EPSG_CODE, StoredSpatialReference};
use wasm_bindgen::prelude::*;

pub use self::geojson::FeatureText;

#[wasm_bindgen(typescript_custom_section)]
const FILES_TYPE: &str = "export interface GeodatabaseFiles {
  read(name: string): Uint8Array;
  contains(name: string): boolean;
}";

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(typescript_type = "GeodatabaseFiles")]
    pub type JsFiles;

    #[wasm_bindgen(method, catch)]
    fn read(this: &JsFiles, name: &str) -> Result<Vec<u8>, js_sys::Error>;

    #[wasm_bindgen(method)]
    fn contains(this: &JsFiles, name: &str) -> bool;
}

impl GeodatabaseFiles for JsFiles {
    fn read(&self, name: &str) -> Result<Vec<u8>, String> {
        JsFiles::read(self, name).map_err(|error| error.message().into())
    }

    fn contains(&self, name: &str) -> bool {
        JsFiles::contains(self, name)
    }
}

fn js_error(error: geoplumb_filegdb::Error) -> JsError {
    JsError::new(&error.to_string())
}

#[wasm_bindgen(js_name = layerNames)]
pub fn layer_names(files: JsFiles) -> Result<Vec<String>, JsError> {
    Ok(Geodatabase::open(files).map_err(js_error)?.layers())
}

pub fn crs_candidates(references: &[StoredSpatialReference]) -> Vec<String> {
    let mut candidates = Vec::new();
    for reference in references {
        for code in [reference.latest_wkid, reference.wkid] {
            let authority = if code <= LARGEST_EPSG_CODE {
                "EPSG"
            } else {
                "ESRI"
            };
            let name = format!("{authority}:{code}");
            if code > 0 && !candidates.contains(&name) {
                candidates.push(name);
            }
        }
        candidates.extend(reference.wkt.clone());
    }
    candidates
}

#[wasm_bindgen(js_name = GeodatabaseLayer)]
pub struct JsLayer {
    features: FeatureText,
}

#[wasm_bindgen(js_class = GeodatabaseLayer)]
impl JsLayer {
    #[wasm_bindgen(constructor)]
    pub fn open(files: JsFiles, name: &str) -> Result<JsLayer, JsError> {
        let table = Geodatabase::open(files)
            .and_then(|geodatabase| geodatabase.table(name))
            .map_err(js_error)?;
        Ok(JsLayer {
            features: FeatureText::new(table),
        })
    }

    #[wasm_bindgen(getter, js_name = hasGeometry)]
    pub fn has_geometry(&self) -> bool {
        self.features.table.geometry.is_some()
    }

    #[wasm_bindgen(js_name = crsCandidates)]
    pub fn crs_candidates(&self) -> Vec<String> {
        match &self.features.table.geometry {
            Some(geometry) => crs_candidates(&geometry.spatial_reference_candidates),
            None => Vec::new(),
        }
    }

    #[wasm_bindgen(js_name = nextFeatures)]
    pub fn next_features(&mut self) -> Result<Option<String>, JsError> {
        self.features.next_features().map_err(js_error)
    }
}
