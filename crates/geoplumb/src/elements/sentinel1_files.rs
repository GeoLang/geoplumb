use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::elements::dimap::root_element;
use crate::elements::file_stamp;
use crate::elements::remote::{HeadAnswer, RemoteRange, SasToken};
use crate::elements::rpc::in_file;
use crate::elements::scene_image::ImageFile;
use crate::elements::sentinel1::Polarisation;
use crate::elements::xml::Element;
use crate::error::{Error, Result};
use crate::spill::fnv1a;

const MANIFEST: &str = "manifest.safe";
pub(crate) const ANNOTATION: &str = "annotation";
pub(crate) const CALIBRATION: &str = "annotation/calibration";
const MEASUREMENT: &str = "measurement";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProductLocation {
    Directory(PathBuf),
    Url {
        url: String,
        sas_token_url: Option<String>,
    },
    StacItem {
        url: String,
        sas_token_url: Option<String>,
    },
}

impl fmt::Display for ProductLocation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ProductLocation::Directory(path) => write!(formatter, "{}", path.display()),
            ProductLocation::Url { url, .. } | ProductLocation::StacItem { url, .. } => {
                write!(formatter, "{url}")
            }
        }
    }
}

// esa's annotation files have a few MB
const MAX_TEXT_BYTES: u64 = 64 << 20;

fn remote_text(range: &RemoteRange, url: &str) -> Result<String> {
    let bytes = range
        .read_object(MAX_TEXT_BYTES)
        .map_err(|e| Error::Source(format!("{url}: {e}")))?
        .ok_or_else(|| Error::Source(format!("{url}: not found")))?;
    String::from_utf8(bytes.to_vec()).map_err(|e| Error::Source(format!("{url}: {e}")))
}

fn stac_item_product_url(item_url: &str) -> Result<String> {
    let in_item = |message: String| Error::Source(format!("{item_url}: {message}"));
    let text = remote_text(&RemoteRange::new(item_url)?, item_url)?;
    let item: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| in_item(format!("is not json: {e}")))?;
    let manifest = item["assets"]
        .as_object()
        .into_iter()
        .flat_map(|assets| assets.values())
        .filter_map(|asset| asset["href"].as_str())
        .find(|href| href.rsplit('/').next() == Some(MANIFEST))
        .ok_or_else(|| in_item(format!("has no asset whose href ends in {MANIFEST}")))?;
    // stac hrefs may be relative to the item
    let product = reqwest::Url::parse(item_url)
        .and_then(|item_url| item_url.join(manifest))
        .and_then(|manifest_url| manifest_url.join("."))
        .map_err(|e| in_item(format!("has href {manifest:?}: {e}")))?;
    Ok(product.to_string())
}

#[derive(Debug, Clone, Copy)]
enum ArchiveNaming {
    Esa,
    CopernicusDataSpaceCog,
    ModeAndPolarisation,
}

impl ArchiveNaming {
    const ALL: [ArchiveNaming; 3] = [
        ArchiveNaming::Esa,
        ArchiveNaming::CopernicusDataSpaceCog,
        ArchiveNaming::ModeAndPolarisation,
    ];

    fn name_of(self, manifest_name: &str) -> Option<String> {
        // planetary computer renames a product's files and keeps esa's names in its manifest
        let (stem, extension) = manifest_name.rsplit_once('.')?;
        match self {
            ArchiveNaming::Esa => Some(manifest_name.to_string()),
            ArchiveNaming::CopernicusDataSpaceCog => Some(format!("{stem}-cog.{extension}")),
            ArchiveNaming::ModeAndPolarisation => {
                let table = ["calibration-", "noise-"]
                    .into_iter()
                    .find(|table| stem.starts_with(table))
                    .unwrap_or("");
                let mut parts = stem[table.len()..].split('-').skip(1);
                let mode = parts.next()?;
                let polarisation = parts.nth(1)?;
                Some(format!("{table}{mode}-{polarisation}.{extension}"))
            }
        }
    }

    fn names_in(self, folder: &str, manifest_files: &[String]) -> Vec<String> {
        manifest_files
            .iter()
            .filter_map(|file| file.rsplit_once('/'))
            .filter(|(file_folder, _)| *file_folder == folder)
            .filter_map(|(_, name)| self.name_of(name))
            .collect()
    }
}

pub(crate) struct ProductText {
    pub(crate) location: PathBuf,
    pub(crate) version: String,
    text: String,
}

impl ProductText {
    pub(crate) fn read(path: &Path) -> Result<ProductText> {
        Ok(ProductText {
            version: file_stamp(path),
            text: fs::read_to_string(path).map_err(|e| in_file(path, e.to_string()))?,
            location: path.to_path_buf(),
        })
    }

    pub(crate) fn root(&self) -> Result<Element> {
        root_element(&self.location, &self.text)
    }

    pub(crate) fn root_named(&self, name: &str) -> Result<Element> {
        let root = self.root()?;
        match root.name == name {
            true => Ok(root),
            false => Err(in_file(
                &self.location,
                format!("is a <{}> file, not a <{name}> file", root.name),
            )),
        }
    }
}

fn is_plain_file_name(name: &str) -> bool {
    // urls also take a backslash as a separator, and %, ? and # end or change a path
    let plain = |byte: u8| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte);
    !name.is_empty() && !name.starts_with('.') && name.bytes().all(plain)
}

fn manifest_files(manifest: &ProductText) -> Result<Vec<String>> {
    let root = manifest.root()?;
    let objects = root.child("dataObjectSection").ok_or_else(|| {
        in_file(
            &manifest.location,
            "has no dataObjectSection, which lists the product's files".to_string(),
        )
    })?;
    objects
        .children_named("dataObject")
        .filter_map(|object| object.child("byteStream")?.child("fileLocation"))
        .filter_map(|location| location.attribute("href"))
        .map(|href| {
            let file = href.strip_prefix("./").unwrap_or(href);
            match file.split('/').all(is_plain_file_name) {
                true => Ok(file.to_string()),
                false => Err(in_file(
                    &manifest.location,
                    format!("lists {href:?}, which is no plain path inside the product"),
                )),
            }
        })
        .collect()
}

struct RemoteDirectory {
    url: String,
    token: Option<Arc<SasToken>>,
}

impl RemoteDirectory {
    fn url_of(&self, file: &str) -> String {
        format!("{}/{file}", self.url)
    }

    fn range(&self, file: &str) -> Result<RemoteRange> {
        RemoteRange::with_token(self.url_of(file), self.token.clone())
    }

    fn text(&self, file: &str) -> Result<ProductText> {
        let url = self.url_of(file);
        let text = remote_text(&self.range(file)?, &url)?;
        Ok(ProductText {
            location: PathBuf::from(url),
            version: format!("content={:016x}", fnv1a(text.as_bytes())),
            text,
        })
    }

    fn found_naming(&self, manifest_files: &[String]) -> Result<ArchiveNaming> {
        let mut tried = Vec::new();
        let mut first_forbidden = None;
        for naming in ArchiveNaming::ALL {
            let names = naming.names_in(ANNOTATION, manifest_files);
            let Some(name) = names.first() else {
                continue;
            };
            let file = format!("{ANNOTATION}/{name}");
            match self.range(&file)?.head_length()? {
                HeadAnswer::Found(_) => return Ok(naming),
                HeadAnswer::NotFound => {}
                // s3 answers 403 for a missing file to a caller without ListBucket permission
                HeadAnswer::Forbidden(detail) => {
                    first_forbidden.get_or_insert(detail);
                }
            }
            tried.push(file);
        }
        if tried.is_empty() {
            return Err(Error::Source(format!(
                "{}: its {MANIFEST} lists no file in {ANNOTATION}",
                self.url
            )));
        }
        if let Some(detail) = first_forbidden {
            return Err(Error::Source(format!(
                "{}: found none of {tried:?}, and the server answered 403 Forbidden, for lack of \
                 permission or, on S3 without list permission, for a missing file: {detail}",
                self.url
            )));
        }
        Err(Error::Source(format!(
            "{}: has none of {tried:?}, the names of the first annotation file of its {MANIFEST}",
            self.url
        )))
    }
}

enum ProductFiles {
    Local(PathBuf),
    Remote {
        directory: RemoteDirectory,
        manifest_files: Vec<String>,
        naming: ArchiveNaming,
    },
}

pub(crate) struct ProductDirectory {
    pub(crate) manifest: ProductText,
    files: ProductFiles,
}

impl ProductDirectory {
    pub(crate) fn open(location: &ProductLocation) -> Result<ProductDirectory> {
        let (url, sas_token_url) = match location {
            ProductLocation::Directory(directory) => {
                return Ok(ProductDirectory {
                    manifest: ProductText::read(&directory.join(MANIFEST))?,
                    files: ProductFiles::Local(directory.clone()),
                });
            }
            ProductLocation::Url { url, sas_token_url } => (url.clone(), sas_token_url),
            ProductLocation::StacItem { url, sas_token_url } => {
                (stac_item_product_url(url)?, sas_token_url)
            }
        };
        if url.contains(['?', '#']) {
            return Err(Error::Source(format!(
                "{location}: file names go after the product's url, so it takes no query, and sas_token_url signs the requests"
            )));
        }
        let directory = RemoteDirectory {
            url: url.trim_end_matches('/').to_string(),
            token: sas_token_url
                .as_deref()
                .map(|token_url| Arc::new(SasToken::new(token_url))),
        };
        let manifest = directory.text(MANIFEST)?;
        // http has no directory listing
        let manifest_files = manifest_files(&manifest)?;
        Ok(ProductDirectory {
            manifest,
            files: ProductFiles::Remote {
                naming: directory.found_naming(&manifest_files)?,
                directory,
                manifest_files,
            },
        })
    }

    fn file_names(&self, folder: &str) -> Result<Vec<String>> {
        match &self.files {
            ProductFiles::Local(directory) => {
                let folder = directory.join(folder);
                let failed = |e: std::io::Error| in_file(&folder, e.to_string());
                fs::read_dir(&folder)
                    .map_err(failed)?
                    .filter_map(|entry| match entry {
                        Ok(entry) => entry.file_name().into_string().ok().map(Ok),
                        Err(e) => Some(Err(failed(e))),
                    })
                    .collect()
            }
            ProductFiles::Remote {
                manifest_files,
                naming,
                ..
            } => Ok(naming.names_in(folder, manifest_files)),
        }
    }

    pub(crate) fn error(&self, file: &str, message: String) -> Error {
        match &self.files {
            ProductFiles::Local(directory) => in_file(&directory.join(file), message),
            ProductFiles::Remote { directory, .. } => {
                Error::Source(format!("{}: {message}", directory.url_of(file)))
            }
        }
    }

    pub(crate) fn polarisation_file(
        &self,
        folder: &str,
        prefix: &str,
        extensions: &[&str],
        polarisation: Polarisation,
    ) -> Result<Option<String>> {
        let mut found: Option<String> = None;
        for name in self.file_names(folder)? {
            let Some((stem, extension)) = name.rsplit_once('.') else {
                continue;
            };
            // esa names files s1a-iw-grd-vv-<times>.xml, and planetary computer iw-vv.xml
            let named = stem.strip_prefix(prefix).is_some_and(|rest| {
                rest.split('-')
                    .any(|part| part.eq_ignore_ascii_case(polarisation.name()))
            });
            if !named || !extensions.contains(&extension) {
                continue;
            }
            let file = format!("{folder}/{name}");
            if let Some(other) = found {
                return Err(self.error(
                    &file,
                    format!("and {other} are both {} files", polarisation.name()),
                ));
            }
            found = Some(file);
        }
        Ok(found)
    }

    fn required_file(
        &self,
        folder: &str,
        prefix: &str,
        extensions: &[&str],
        polarisation: Polarisation,
    ) -> Result<String> {
        self.polarisation_file(folder, prefix, extensions, polarisation)?
            .ok_or_else(|| {
                self.error(
                    folder,
                    format!("has no {prefix}{} file", polarisation.name()),
                )
            })
    }

    pub(crate) fn xml(
        &self,
        folder: &str,
        prefix: &str,
        polarisation: Polarisation,
    ) -> Result<ProductText> {
        let file = self.required_file(folder, prefix, &["xml"], polarisation)?;
        match &self.files {
            ProductFiles::Local(directory) => ProductText::read(&directory.join(file)),
            ProductFiles::Remote { directory, .. } => directory.text(&file),
        }
    }

    pub(crate) fn image(&self, polarisation: Polarisation) -> Result<ImageFile> {
        let file = self.required_file(MEASUREMENT, "", &["tiff", "tif"], polarisation)?;
        match &self.files {
            ProductFiles::Local(directory) => ImageFile::open(&directory.join(file)),
            ProductFiles::Remote { directory, .. } => {
                ImageFile::open_url(&directory.url_of(&file), directory.range(&file)?)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifests_with_a_path_that_leaves_the_product_are_refused() {
        let manifest = |href: &str| ProductText {
            location: PathBuf::from(MANIFEST),
            version: String::new(),
            text: format!(
                r#"<XFDU><dataObjectSection><dataObject><byteStream><fileLocation href="{href}"/></byteStream></dataObject></dataObjectSection></XFDU>"#
            ),
        };
        let listed = manifest_files(&manifest("./annotation/s1a-iw-grd-vv-001.xml")).unwrap();
        assert_eq!(listed, ["annotation/s1a-iw-grd-vv-001.xml"]);
        for href in [
            "../other/annotation/a-iw-grd-vv-001.xml",
            "/annotation/a-iw-grd-vv-001.xml",
            r"annotation/..\..\other\a-iw-grd-vv-001.xml",
            "annotation/%2e%2e%2fa-iw-grd-vv-001.xml",
            "annotation/a-iw-grd-vv-001?b.xml",
        ] {
            let error = manifest_files(&manifest(href)).unwrap_err().to_string();
            assert!(error.contains("no plain path"), "{href}: {error}");
        }
    }

    #[test]
    fn each_archive_has_its_names_for_the_files_of_the_manifest() {
        let times = "20251025t172340-20251025t172405-061585-07b12b-001";
        let files = [
            format!("annotation/s1a-iw-grd-vv-{times}.xml"),
            format!("annotation/calibration/noise-s1a-iw-grd-vv-{times}.xml"),
            format!("annotation/rfi/rfi-s1a-iw-grd-vv-{times}.xml"),
            format!("measurement/s1a-iw-grd-vv-{times}.tiff"),
        ];
        for (naming, annotation, noise, measurement) in [
            (
                ArchiveNaming::Esa,
                format!("s1a-iw-grd-vv-{times}.xml"),
                format!("noise-s1a-iw-grd-vv-{times}.xml"),
                format!("s1a-iw-grd-vv-{times}.tiff"),
            ),
            (
                ArchiveNaming::CopernicusDataSpaceCog,
                format!("s1a-iw-grd-vv-{times}-cog.xml"),
                format!("noise-s1a-iw-grd-vv-{times}-cog.xml"),
                format!("s1a-iw-grd-vv-{times}-cog.tiff"),
            ),
            (
                ArchiveNaming::ModeAndPolarisation,
                "iw-vv.xml".to_string(),
                "noise-iw-vv.xml".to_string(),
                "iw-vv.tiff".to_string(),
            ),
        ] {
            assert_eq!(naming.names_in(ANNOTATION, &files), [annotation]);
            assert_eq!(naming.names_in(CALIBRATION, &files), [noise]);
            assert_eq!(naming.names_in(MEASUREMENT, &files), [measurement]);
        }
    }
}
