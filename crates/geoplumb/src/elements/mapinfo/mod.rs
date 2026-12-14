mod coordsys;
mod fields;
mod mif;
mod objects;
mod tab;

use std::path::{Path, PathBuf};

use super::ogr_text::gdal_atoll;
use super::vector::{OgrLayer, VecSrc};
use crate::caps::Crs;
use crate::error::{Error, Result};

pub fn read_mapinfo(path: &Path) -> Result<OgrLayer> {
    let named = |message: String| Error::Source(format!("{}: {message}", path.display()));
    let extension = path
        .extension()
        .map(|extension| extension.to_string_lossy().to_ascii_lowercase());
    match extension.as_deref() {
        Some("mif" | "mid") => mif::read_mif(path).map_err(named),
        Some("tab") => tab::read_tab(path).map_err(named),
        _ => Err(named(
            "geoplumb reads mapinfo .tab, .mif and .mid files, other extensions are unsupported"
                .to_string(),
        )),
    }
}

impl VecSrc {
    pub fn from_mapinfo(path: &Path, crs: Option<Crs>) -> Result<Self> {
        let named = |message: &str| Error::Source(format!("{}: {message}", path.display()));
        let layer = read_mapinfo(path)?;
        let crs = crs.or(layer.crs).ok_or_else(|| {
            named("the file's coordinate system is NonEarth or unreadable, pass a crs")
        })?;
        if layer
            .collection
            .features
            .iter()
            .all(|feature| feature.geometry.is_none())
        {
            return Err(named("the file holds no feature with a geometry"));
        }
        VecSrc::new(layer.collection, crs)
    }
}

fn existing_file_with_extension(path: &Path, extension: &str) -> Option<PathBuf> {
    // gdal's TABAdjustFilenameExtension tries the extension as given, upper cased, lower cased, then any case
    let candidates = [
        extension.to_string(),
        extension.to_ascii_uppercase(),
        extension.to_ascii_lowercase(),
    ];
    if let Some(found) = candidates
        .iter()
        .map(|extension| path.with_extension(extension))
        .find(|candidate| candidate.exists())
    {
        return Some(found);
    }
    let wanted = path.with_extension(extension);
    let name = wanted.file_name()?;
    let directory = match wanted.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    std::fs::read_dir(directory)
        .ok()?
        .filter_map(|entry| entry.ok())
        .find(|entry| entry.file_name().eq_ignore_ascii_case(name))
        .map(|entry| wanted.with_file_name(entry.file_name()))
}

fn tokens(line: &[u8], delimiters: &[u8]) -> Vec<Vec<u8>> {
    // gdal's CSLTokenizeString2 honouring double quoted strings and dropping empty tokens
    let mut tokens = Vec::new();
    let mut at = 0;
    while at < line.len() {
        let mut token = Vec::new();
        let mut in_string = false;
        while at < line.len() {
            let byte = line[at];
            if !in_string && delimiters.contains(&byte) {
                at += 1;
                break;
            }
            if byte == b'"' {
                in_string = !in_string;
                at += 1;
                continue;
            }
            if in_string && byte == b'\\' && matches!(line.get(at + 1), Some(b'"' | b'\\')) {
                at += 1;
            }
            token.push(line[at]);
            at += 1;
        }
        if !token.is_empty() {
            tokens.push(token);
        }
    }
    tokens
}

fn split_lines(bytes: &[u8]) -> Vec<&[u8]> {
    // gdal's CPLReadLineL ends a line at \r\n, \n\r, \r or \n, and starts no empty line after a final line break
    let mut lines = Vec::new();
    let mut start = 0;
    let mut at = 0;
    while at < bytes.len() {
        if !matches!(bytes[at], b'\r' | b'\n') {
            at += 1;
            continue;
        }
        lines.push(&bytes[start..at]);
        let pair = matches!(
            (bytes[at], bytes.get(at + 1)),
            (b'\r', Some(b'\n')) | (b'\n', Some(b'\r'))
        );
        at += if pair { 2 } else { 1 };
        start = at;
    }
    if start < bytes.len() {
        lines.push(&bytes[start..]);
    }
    lines
}

fn starts_with_word(text: &[u8], word: &str) -> bool {
    text.len() >= word.len() && text[..word.len()].eq_ignore_ascii_case(word.as_bytes())
}

fn atoi(token: &[u8]) -> i32 {
    // c's atoi keeps the low 32 bits of strtol
    gdal_atoll(&String::from_utf8_lossy(token)) as i32
}
