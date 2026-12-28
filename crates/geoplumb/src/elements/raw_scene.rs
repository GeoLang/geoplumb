use std::fs;
use std::path::Path;

use terrano_core::SampleFormat;

use crate::caps::Crs;
use crate::elements::reproject::{SuggestedWarpOutput, suggested_warp_output};
use crate::elements::rpc::{KeywordText, in_file, sibling};
use crate::elements::scene_image::SceneImage;
use crate::elements::sensor_heights::SensorHeights;
use crate::elements::sensor_ortho::{OpenedScene, SceneProduct, SensorImagePixels, open_scene};
use crate::elements::xml::parse_xml;
use crate::error::{Error, Result};
use crate::window::Bbox;

pub struct SceneFootprint {
    pub extent: Bbox,
    pub resolution: f64,
}

pub struct RawScene {
    opened: OpenedScene,
    colour_bands: Option<[usize; 3]>,
}

impl RawScene {
    pub fn open(product: &SceneProduct) -> Result<RawScene> {
        let opened = open_scene(product, false)?;
        let colour_bands = match product {
            SceneProduct::GeoTiff(path) | SceneProduct::Til(path) => {
                digital_globe_colour_bands(path)?
            }
            // airbus writes red, green and blue first, whatever the order of the bands in the DIM
            SceneProduct::Dimap(_) => (opened.image.bands() >= 3).then_some([0, 1, 2]),
            SceneProduct::Sentinel1(_) => (opened.image.bands() == 2).then_some([0, 1, 0]),
        };
        Ok(RawScene {
            colour_bands: colour_bands
                .filter(|bands| bands.iter().all(|band| *band < opened.image.bands().into())),
            opened,
        })
    }

    pub fn image(&self) -> &SceneImage {
        &self.opened.image
    }

    pub fn sample_format(&self) -> SampleFormat {
        self.opened.image.sample_format()
    }

    pub fn declares_nodata(&self) -> Result<bool> {
        let dtype = self.opened.image.dtype(None)?;
        Ok(dtype.declared_nodata().is_some())
    }

    pub fn colour_bands(&self) -> Option<[usize; 3]> {
        self.colour_bands
    }

    pub fn middle_longitude_latitude(&self) -> (f64, f64) {
        self.opened.geometry.scene_point()
    }

    pub fn lowest_listed_height(&self) -> Option<f64> {
        self.opened.geometry.lowest_listed_height()
    }

    // the ground that the scene shows, whatever the height of the terrain there
    pub fn footprint(&self, crs: &Crs) -> Result<SceneFootprint> {
        let (lowest, highest) = self.opened.geometry.lowest_and_highest_ground();
        let middle = self.footprint_at_height(crs, (lowest + highest) / 2.0)?;
        let low = self.footprint_at_height(crs, lowest)?;
        let high = self.footprint_at_height(crs, highest)?;
        Ok(SceneFootprint {
            extent: middle.extent.union(&low.extent).union(&high.extent),
            resolution: middle.resolution,
        })
    }

    fn footprint_at_height(&self, crs: &Crs, height: f64) -> Result<SuggestedWarpOutput> {
        let transform = |from: &Crs, to: &Crs| {
            projicio_core::Transform::new(&from.transform_input(), &to.transform_input())
                .map_err(|e| Error::Projection(e.to_string()))
        };
        let heights = SensorHeights::Constant(height);
        let base = self.opened.image.levels()[0];
        let model = self.opened.geometry.full_size_model(&heights)?;
        let image_pixels = SensorImagePixels {
            model: model.as_ref(),
            heights: &heights,
            wgs84_to_output: &transform(&Crs::wgs84(), crs)?,
            output_to_wgs84: &transform(crs, &Crs::wgs84())?,
        };
        suggested_warp_output(&image_pixels, base.width as f64, base.height as f64)
    }
}

fn digital_globe_colour_bands(image: &Path) -> Result<Option<[usize; 3]>> {
    let Some(stem) = image.file_stem().and_then(|stem| stem.to_str()) else {
        return Ok(None);
    };
    let read = |file: &Path| fs::read_to_string(file).map_err(|e| in_file(file, e.to_string()));
    let groups: Vec<String> = if let Some(imd) = sibling(image, &format!("{stem}.IMD"))? {
        let text = read(&imd)?;
        let keywords = KeywordText::parse(&text).map_err(|message| in_file(&imd, message))?;
        let mut groups: Vec<String> = keywords
            .names()
            .filter_map(|name| name.split_once('.'))
            .map(|(group, _)| group.to_ascii_uppercase())
            .collect();
        groups.dedup();
        groups
    } else if let Some(xml) = sibling(image, &format!("{stem}.XML"))? {
        let document = parse_xml(&read(&xml)?).map_err(|message| in_file(&xml, message))?;
        let imd = document
            .children
            .first()
            .and_then(|root| root.child_ignoring_case("IMD"));
        imd.map_or(Vec::new(), |imd| {
            let names = imd.children.iter().map(|child| &child.name);
            names.map(|name| name.to_ascii_uppercase()).collect()
        })
    } else {
        return Ok(None);
    };
    // digitalglobe writes one BAND_ group for each band of the image, in their order
    let bands: Vec<&String> = groups
        .iter()
        .filter(|group| group.starts_with("BAND_"))
        .collect();
    let place = |name: &str| bands.iter().position(|band| *band == name);
    Ok(match (place("BAND_R"), place("BAND_G"), place("BAND_B")) {
        (Some(red), Some(green), Some(blue)) => Some([red, green, blue]),
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_footprint_has_the_ground_of_the_lowest_and_the_highest_terrain() {
        let directory = tempfile::tempdir().unwrap();
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/rpc_fixture");
        let scene = directory.path().join("scene.tif");
        fs::copy(fixtures.join("rpc_scene.tif"), &scene).unwrap();
        fs::copy(
            fixtures.join("md_dg.RPB"),
            directory.path().join("scene.RPB"),
        )
        .unwrap();
        let scene = RawScene::open(&SceneProduct::GeoTiff(scene)).unwrap();
        let crs = Crs::from_epsg(32633).unwrap();
        let found = scene.footprint(&crs).unwrap().extent;
        // the RPB has height offset 95 and scale 501
        let extents = [-406.0, 95.0, 596.0]
            .map(|height| scene.footprint_at_height(&crs, height).unwrap().extent);
        let whole = extents[0].union(&extents[1]).union(&extents[2]);
        assert_eq!(found, whole);
        // the satellite looks from the side, so the same pixel is on other ground at another height
        assert!((extents[0].min_x - extents[2].min_x).abs() > 50.0);
    }

    const PRODUCT: &str = "bandId = \"MS1\";\nnumRows = 9;\n";

    fn band_group(name: &str) -> String {
        format!("BEGIN_GROUP = {name}\n\tULLon = 1.0;\n\tULLat = 2.0;\nEND_GROUP = {name}\n")
    }

    #[test]
    fn worldview_colours_are_where_the_imd_or_the_isd_xml_lists_them() {
        let directory = tempfile::tempdir().unwrap();
        let image = directory.path().join("scene.TIL");
        let colours = || digital_globe_colour_bands(&image).unwrap();
        assert_eq!(colours(), None);

        let isd = "<isd><IMD><BAND_B/><BAND_G/><BAND_R/><BAND_N/><IMAGE/></IMD></isd>";
        fs::write(directory.path().join("scene.XML"), isd).unwrap();
        assert_eq!(colours(), Some([2, 1, 0]));

        let bands = ["C", "B", "G", "Y", "R", "RE", "N", "N2"].map(|band| format!("BAND_{band}"));
        let groups: String = bands.iter().map(|name| band_group(name)).collect();
        let imd = format!("{PRODUCT}{groups}{}END;\n", band_group("IMAGE_1"));
        fs::write(directory.path().join("scene.IMD"), imd).unwrap();
        assert_eq!(colours(), Some([4, 2, 1]));

        let imd = format!("{PRODUCT}{}END;\n", band_group("BAND_P"));
        fs::write(directory.path().join("scene.IMD"), imd).unwrap();
        assert_eq!(colours(), None);
    }
}
