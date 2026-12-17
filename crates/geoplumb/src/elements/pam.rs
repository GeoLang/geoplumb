use std::path::{Path, PathBuf};

use terrano_core::{CogReader, Nodata, RangeRead, SampleFormat};

use crate::caps::Crs;
use crate::elements::vrt::{geotransform_numbers, nodata_number};
use crate::elements::xml::parse_xml;

pub(crate) fn sidecar_path(path: &Path, extension: &str) -> PathBuf {
    let mut sidecar = path.as_os_str().to_owned();
    sidecar.push(extension);
    PathBuf::from(sidecar)
}

pub struct PamDataset {
    pub crs: Option<Crs>,
    pub(crate) geotransform: Option<[f64; 6]>,
    pub nodata: Vec<Option<Nodata>>,
}

impl PamDataset {
    pub fn georeference<R: RangeRead>(&self, reader: CogReader<R>) -> CogReader<R> {
        // gdal GTiff GEOREF_SOURCES lists PAM before INTERNAL by default
        match self.geotransform {
            None => reader,
            Some(geotransform) => reader.with_geotransform(geotransform),
        }
    }
}

pub fn read_pam(
    path: &Path,
    bands: usize,
    format: SampleFormat,
) -> std::result::Result<PamDataset, String> {
    let pam = sidecar_path(path, ".aux.xml");
    let text = match std::fs::read_to_string(&pam) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(PamDataset {
                crs: None,
                geotransform: None,
                nodata: vec![None; bands],
            });
        }
        Err(e) => return Err(format!("{}: {e}", pam.display())),
    };
    let in_pam = |message: String| format!("{}: {message}", pam.display());
    let document = parse_xml(&text).map_err(in_pam)?;
    let root = document
        .child("PAMDataset")
        .ok_or_else(|| in_pam("the root element is not PAMDataset".into()))?;
    let crs = root
        .child("SRS")
        .map(|srs| Crs::parse(&srs.text))
        .transpose()
        .map_err(|e| in_pam(e.to_string()))?;
    let geotransform = root
        .child("GeoTransform")
        .map(|geotransform| geotransform_numbers(&geotransform.text))
        .transpose()
        .map_err(in_pam)?;
    let mut nodata = vec![None; bands];
    for band in root.children_named("PAMRasterBand") {
        let index = band
            .attribute("band")
            .and_then(|text| text.trim().parse::<usize>().ok())
            .filter(|index| (1..=bands).contains(index))
            .ok_or_else(|| in_pam(format!("a PAMRasterBand is not one of bands 1 to {bands}")))?;
        nodata[index - 1] = band
            .child("NoDataValue")
            .map(|value| nodata_number(&value.text, "NoDataValue", format))
            .transpose()
            .map_err(in_pam)?;
    }
    Ok(PamDataset {
        crs,
        geotransform,
        nodata,
    })
}
