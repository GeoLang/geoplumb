// adapted from glass2glass g2g-core/src/caps.rs (MPL-2.0), see DESIGN.md
// negotiation fixes dtype, bands, crs and chunk size per link, resolution
// stays a range on the fixed caps and is checked per pull

use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, LazyLock, Mutex};

use projicio_core::epsg::{self, CrsKind};
use projicio_core::iso19111;
use projicio_core::iso19111::authority_factory::create_coordinate_reference_system;
use projicio_core::iso19111::coordinate_system::AxisDirection;
use projicio_core::registry::{self, CrsCode};
use terrano_core::{
    Complex, GT_RASTER_TYPE_KEY, GeoKey, GeoKeyDirectory, GeoKeyValue, Nodata,
    RASTER_PIXEL_IS_AREA, SampleFormat, TypedBand,
};

use crate::error::Error;

#[derive(Clone)]
pub struct Crs {
    definition: Arc<str>,
    epsg: Option<u32>,
}

#[derive(PartialEq, Eq, PartialOrd, Hash)]
enum CrsEqualityKey<'a> {
    Epsg(u32),
    Definition(&'a str),
}

static EPSG_DEFINITIONS: LazyLock<Mutex<HashMap<u32, Arc<str>>>> = LazyLock::new(Mutex::default);

pub(crate) fn epsg_identifier(crs: &iso19111::Crs) -> Option<u32> {
    crs.identifiers()
        .iter()
        .find(|identifier| identifier.code_space == "EPSG")
        .and_then(|identifier| identifier.code.parse().ok())
}

fn horizontal_part(crs: &iso19111::Crs) -> &iso19111::Crs {
    match crs {
        iso19111::Crs::Compound(compound) => &compound.components[0],
        other => other,
    }
}

fn is_proj_string(text: &str) -> bool {
    text.starts_with('+') || text.starts_with("proj=")
}

pub(crate) fn esri_wkt_match(
    wkt: &str,
    minimum_confidence: u8,
) -> crate::error::Result<iso19111::Crs> {
    let projicio_error = |e: projicio_core::Error| Error::Crs(e.to_string());
    let parsed = iso19111::Crs::from_wkt(wkt).map_err(projicio_error)?;
    if epsg_identifier(&parsed).is_some() {
        return Ok(parsed);
    }
    let identified = parsed
        .identify_in(projicio_core::operation_factory::OperationAuthority::Epsg)
        .map_err(projicio_error)?;
    // gdal's FindBestMatch takes the only match at the minimum confidence or more
    let confident: Vec<_> = identified
        .into_iter()
        .filter(|matched| matched.confidence >= minimum_confidence)
        .collect();
    match <[_; 1]>::try_from(confident) {
        Ok([only]) if epsg_identifier(&only.crs).is_some() => Ok(only.crs),
        _ => Ok(parsed),
    }
}

impl Crs {
    pub fn wgs84() -> Crs {
        Crs::from_epsg(4326).expect("projicio's registry holds EPSG:4326")
    }

    pub fn web_mercator() -> Crs {
        Crs::from_epsg(3857).expect("projicio's registry holds EPSG:3857")
    }

    pub fn from_epsg(code: u32) -> crate::error::Result<Crs> {
        if let Some(definition) = EPSG_DEFINITIONS.lock().unwrap().get(&code) {
            return Ok(Crs {
                definition: Arc::clone(definition),
                epsg: Some(code),
            });
        }
        let crs = create_coordinate_reference_system(code)
            .map_err(|e| Error::Crs(format!("EPSG:{code}: {e}")))?;
        if matches!(crs, iso19111::Crs::Compound(_)) {
            return Crs::from_projicio(&crs);
        }
        let definition: Arc<str> = crs.to_projjson().into();
        EPSG_DEFINITIONS
            .lock()
            .unwrap()
            .insert(code, Arc::clone(&definition));
        Ok(Crs {
            definition,
            epsg: Some(code),
        })
    }

    pub fn from_code_or_replacement(code: CrsCode<'_>) -> crate::error::Result<Crs> {
        // gdal's importFromEPSGA takes a deprecated crs's replacement where proj.db lists exactly one
        let code = match registry::non_deprecated_crs(code).as_slice() {
            [replacement] => *replacement,
            _ => code,
        };
        match code {
            CrsCode::Epsg(code) => Crs::from_epsg(code),
            other => {
                let crs = iso19111::Crs::from_user_input(&other.to_string())
                    .map_err(|e| Error::Crs(format!("{other}: {e}")))?;
                Crs::without_epsg(&crs)
            }
        }
    }

    pub fn parse(text: &str) -> crate::error::Result<Crs> {
        let text = text.trim();
        if let Some((authority, code)) = text.split_once(':')
            && authority.eq_ignore_ascii_case("EPSG")
            && !code.contains('+')
        {
            let code = code
                .parse::<u32>()
                .map_err(|_| Error::Crs(format!("crs {text:?} is not EPSG:<code>")))?;
            // gdal's SetFromUserInput reads EPSG:<code> through importFromEPSG
            return Crs::from_code_or_replacement(CrsCode::Epsg(code));
        }
        Crs::from_projicio(&Crs::parse_projicio(text)?)
    }

    pub fn parse_projicio(text: &str) -> crate::error::Result<iso19111::Crs> {
        let text = text.trim();
        if let Some((authority, _)) = text.split_once(':')
            && authority.eq_ignore_ascii_case("EPSG")
        {
            return iso19111::Crs::from_user_input(text)
                .map_err(|e| Error::Crs(format!("crs {text:?}: {e}")));
        }
        let parsed = if text.starts_with('{') {
            iso19111::Crs::from_projjson(text)
        } else if is_proj_string(text) {
            iso19111::Crs::from_proj_string(text)
        } else {
            iso19111::Crs::from_wkt(text)
        };
        parsed.map_err(|e| {
            Error::Crs(format!(
                "crs {text:?} is not EPSG:<code>, WKT, PROJJSON or a PROJ string: {e}"
            ))
        })
    }

    pub(crate) fn from_esri_wkt(wkt: &str) -> crate::error::Result<Crs> {
        // gdal's FindBestMatch takes confidence 90 when not told otherwise
        Crs::from_identified(&esri_wkt_match(wkt, 90)?)
    }

    pub(crate) fn from_identified(crs: &iso19111::Crs) -> crate::error::Result<Crs> {
        match epsg_identifier(crs) {
            Some(code) => Crs::from_epsg(code),
            None => Crs::without_epsg(crs),
        }
    }

    pub fn from_projicio(crs: &iso19111::Crs) -> crate::error::Result<Crs> {
        let horizontal = horizontal_part(crs);
        match epsg_identifier(horizontal) {
            Some(code) => Crs::from_epsg(code),
            None => Crs::without_epsg(horizontal),
        }
    }

    pub fn without_epsg(crs: &iso19111::Crs) -> crate::error::Result<Crs> {
        let definition = horizontal_part(crs).to_projjson();
        // projicio's Transform::new and Display parse the definition again, so one projicio cannot read fails here
        iso19111::Crs::from_projjson(&definition).map_err(|e| {
            Error::Crs(format!(
                "projicio cannot read back the projjson it wrote for {}: {e}",
                crs.name()
            ))
        })?;
        Ok(Crs {
            definition: definition.into(),
            epsg: None,
        })
    }

    pub(crate) fn from_stored_definition(definition: &str) -> crate::error::Result<Crs> {
        iso19111::Crs::from_projjson(definition)
            .map_err(|e| Error::Crs(format!("a stored crs definition: {e}")))?;
        Ok(Crs {
            definition: definition.into(),
            epsg: None,
        })
    }

    pub(crate) fn unreferenced() -> Crs {
        const UNREFERENCED: &str = r#"{"type":"EngineeringCRS","name":"none","datum":{"name":"none"},"coordinate_system":{"subtype":"Cartesian","axis":[{"name":"Easting","abbreviation":"E","direction":"east","unit":"metre"},{"name":"Northing","abbreviation":"N","direction":"north","unit":"metre"}]}}"#;
        Crs {
            definition: UNREFERENCED.into(),
            epsg: None,
        }
    }

    pub fn from_geo_keys(keys: &GeoKeyDirectory) -> crate::error::Result<Crs> {
        if let Some(code) = keys.epsg() {
            // gdal's GTIFGetOGISDefnAsOSR reads the projected and geographic crs codes through importFromEPSG
            return Crs::from_code_or_replacement(CrsCode::Epsg(u32::from(code)));
        }
        // gdal reads a geotiff without geokeys as it reads one whose keys give only the raster type, without a crs
        let raster_type_only = GeoKeyDirectory {
            keys: vec![GeoKey {
                id: GT_RASTER_TYPE_KEY,
                value: GeoKeyValue::Short(RASTER_PIXEL_IS_AREA),
            }],
        };
        let keys = match keys.keys.is_empty() {
            true => &raster_type_only,
            false => keys,
        };
        let crs = iso19111::Crs::from_geokeys(keys)
            .map_err(|e| Error::Source(format!("the geotiff geokeys give no crs: {e}")))?;
        Crs::from_projicio(&crs)
    }

    pub fn epsg(&self) -> Option<u32> {
        self.epsg
    }

    pub fn definition(&self) -> &str {
        &self.definition
    }

    pub fn projicio(&self) -> crate::error::Result<iso19111::Crs> {
        iso19111::Crs::from_projjson(&self.definition)
            .map_err(|e| Error::Crs(format!("{self}: {e}")))
    }

    pub fn transform_input(&self) -> Cow<'_, str> {
        match self.epsg {
            Some(code) => Cow::Owned(format!("EPSG:{code}")),
            None => Cow::Borrowed(&self.definition),
        }
    }

    pub fn is_geographic(&self) -> crate::error::Result<bool> {
        let Some(code) = self.epsg else {
            let crs = self.projicio()?;
            let without_bound = match &crs {
                iso19111::Crs::Bound(bound) => &*bound.source_crs,
                other => other,
            };
            return Ok(matches!(without_bound, iso19111::Crs::Geographic(_)));
        };
        let metadata = epsg::metadata(code)
            .ok_or_else(|| Error::Crs(format!("{self} is not in projicio's epsg registry")))?;
        Ok(metadata.kind == CrsKind::Geographic)
    }

    pub fn metres_per_unit(&self) -> crate::error::Result<f64> {
        let crs = self.projicio()?;
        let horizontal = match &crs {
            iso19111::Crs::Bound(bound) => &*bound.source_crs,
            other => other,
        };
        match horizontal {
            iso19111::Crs::Geographic(geographic) => {
                // an angle is as long as its arc along the equator
                let semi_major = &geographic.datum.ellipsoid().semi_major_axis;
                Ok(geographic.coordinate_system.axes[0].unit.conversion_to_si
                    * semi_major.value
                    * semi_major.unit.conversion_to_si)
            }
            iso19111::Crs::Projected(projected) => {
                Ok(projected.coordinate_system.axes[0].unit.conversion_to_si)
            }
            _ => Err(Error::Crs(format!(
                "the unit of {self} has no length on the ground, the crs is neither geographic nor projected"
            ))),
        }
    }

    pub(crate) fn lists_northing_first(&self) -> crate::error::Result<bool> {
        let crs = self.projicio()?;
        let axes = match &crs {
            iso19111::Crs::Geographic(geographic) => &geographic.coordinate_system.axes,
            iso19111::Crs::Projected(projected) => &projected.coordinate_system.axes,
            _ => return Ok(false),
        };
        let named =
            |index: usize, prefix: &str| axes[index].name.to_ascii_lowercase().starts_with(prefix);
        // gdal's EPSGTreatsAsLatLong and EPSGTreatsAsNorthingEasting are true for these axes
        Ok(match (axes[0].direction, axes[1].direction) {
            (AxisDirection::North, AxisDirection::East) => true,
            (AxisDirection::North, AxisDirection::North)
            | (AxisDirection::South, AxisDirection::South) => {
                named(0, "northing") && named(1, "easting")
            }
            _ => false,
        })
    }

    pub fn geo_keys(&self) -> crate::error::Result<Option<GeoKeyDirectory>> {
        if *self == Crs::unreferenced() {
            return Ok(Some(GeoKeyDirectory::default()));
        }
        let Some(epsg) = self.epsg else {
            return self
                .projicio()?
                .to_geokeys()
                .map_err(|e| Error::Write(format!("{self} has no geotiff geokeys: {e}")));
        };
        let code = u16::try_from(epsg).map_err(|_| {
            Error::Write(format!(
                "{self} does not fit the 16 bit epsg key of a geotiff"
            ))
        })?;
        let metadata = epsg::metadata(epsg)
            .ok_or_else(|| Error::Write(format!("{self} is not in the epsg registry")))?;
        match metadata.kind {
            CrsKind::Geographic => Ok(Some(GeoKeyDirectory::geographic(code))),
            CrsKind::Projected => Ok(Some(GeoKeyDirectory::projected(code))),
            CrsKind::Other => Err(Error::Write(format!(
                "{self} is neither geographic nor projected, the two kinds a geotiff stores by code"
            ))),
        }
    }

    fn equality_key(&self) -> CrsEqualityKey<'_> {
        match self.epsg {
            Some(code) => CrsEqualityKey::Epsg(code),
            None => CrsEqualityKey::Definition(&self.definition),
        }
    }
}

impl PartialEq for Crs {
    fn eq(&self, other: &Crs) -> bool {
        self.equality_key() == other.equality_key()
    }
}

impl Eq for Crs {}

impl Hash for Crs {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.equality_key().hash(state);
    }
}

// PartialOrd only because SetField needs it, the order means nothing
impl PartialOrd for Crs {
    fn partial_cmp(&self, other: &Crs) -> Option<Ordering> {
        self.equality_key().partial_cmp(&other.equality_key())
    }
}

impl fmt::Debug for Crs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Crs({})", self.transform_input())
    }
}

impl fmt::Display for Crs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.epsg {
            Some(code) => write!(f, "EPSG:{code}"),
            None => {
                let crs = iso19111::Crs::from_projjson(&self.definition)
                    .expect("a crs without a code holds projjson projicio read back");
                write!(f, "{}", crs.name())
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Hash)]
pub enum Dtype {
    U8 { nodata: Option<u8> },
    I8 { nodata: Option<i8> },
    U16 { nodata: Option<u16> },
    I16 { nodata: Option<i16> },
    U32 { nodata: Option<u32> },
    I32 { nodata: Option<i32> },
    F32,
    F64,
    I64 { nodata: Option<i64> },
    U64 { nodata: Option<u64> },
    CI16 { nodata_bits: Option<u64> },
    CI32 { nodata_bits: Option<u64> },
    CF32 { nodata_bits: Option<u64> },
    CF64 { nodata_bits: Option<u64> },
}

pub(crate) const GDAL_TYPE_NAMES: [(SampleFormat, &str); 14] = [
    (SampleFormat::U8, "Byte"),
    (SampleFormat::I8, "Int8"),
    (SampleFormat::U16, "UInt16"),
    (SampleFormat::I16, "Int16"),
    (SampleFormat::U32, "UInt32"),
    (SampleFormat::I32, "Int32"),
    (SampleFormat::F32, "Float32"),
    (SampleFormat::F64, "Float64"),
    (SampleFormat::I64, "Int64"),
    (SampleFormat::U64, "UInt64"),
    (SampleFormat::CI16, "CInt16"),
    (SampleFormat::CI32, "CInt32"),
    (SampleFormat::CF32, "CFloat32"),
    (SampleFormat::CF64, "CFloat64"),
];

pub fn gdal_type_name(format: SampleFormat) -> &'static str {
    let (_, name) = GDAL_TYPE_NAMES
        .iter()
        .find(|(known, _)| *known == format)
        .expect("the table lists every sample format");
    name
}

pub fn format_label(format: SampleFormat) -> &'static str {
    match format.fits_f64() {
        true => format.name(),
        false => gdal_type_name(format),
    }
}

pub(crate) fn gdal_type(name: &str) -> Option<SampleFormat> {
    // gdal names Byte UInt8 too
    let name = if name == "UInt8" { "Byte" } else { name };
    GDAL_TYPE_NAMES
        .iter()
        .find(|(_, known)| *known == name)
        .map(|&(format, _)| format)
}

fn checked_nodata<T: terrano_core::Sample>(
    nodata: Option<Nodata>,
) -> crate::error::Result<Option<T::Nodata>> {
    nodata
        .map(|declared| {
            T::nodata(declared).ok_or_else(|| {
                Error::Terrano(terrano_core::Error::InvalidInput(format!(
                    "nodata {declared} is not a {} value",
                    T::FORMAT.name()
                )))
            })
        })
        .transpose()
}

impl Dtype {
    pub fn of(band: &TypedBand) -> Dtype {
        Dtype::from_format(band.format(), band.declared_nodata())
            .expect("the nodata of a band is a value of its type")
    }

    pub fn from_format(
        format: SampleFormat,
        nodata: Option<impl Into<Nodata>>,
    ) -> crate::error::Result<Dtype> {
        let nodata = nodata.map(Into::into);
        Ok(match format {
            SampleFormat::U8 => Dtype::U8 {
                nodata: checked_nodata::<u8>(nodata)?,
            },
            SampleFormat::I8 => Dtype::I8 {
                nodata: checked_nodata::<i8>(nodata)?,
            },
            SampleFormat::U16 => Dtype::U16 {
                nodata: checked_nodata::<u16>(nodata)?,
            },
            SampleFormat::I16 => Dtype::I16 {
                nodata: checked_nodata::<i16>(nodata)?,
            },
            SampleFormat::U32 => Dtype::U32 {
                nodata: checked_nodata::<u32>(nodata)?,
            },
            SampleFormat::I32 => Dtype::I32 {
                nodata: checked_nodata::<i32>(nodata)?,
            },
            SampleFormat::F32 => Dtype::F32,
            SampleFormat::F64 => Dtype::F64,
            SampleFormat::I64 => Dtype::I64 {
                nodata: checked_nodata::<i64>(nodata)?,
            },
            SampleFormat::U64 => Dtype::U64 {
                nodata: checked_nodata::<u64>(nodata)?,
            },
            SampleFormat::CI16 => Dtype::CI16 {
                nodata_bits: checked_nodata::<Complex<i16>>(nodata)?.map(f64::to_bits),
            },
            SampleFormat::CI32 => Dtype::CI32 {
                nodata_bits: checked_nodata::<Complex<i32>>(nodata)?.map(f64::to_bits),
            },
            SampleFormat::CF32 => Dtype::CF32 {
                nodata_bits: checked_nodata::<Complex<f32>>(nodata)?.map(f64::to_bits),
            },
            SampleFormat::CF64 => Dtype::CF64 {
                nodata_bits: checked_nodata::<Complex<f64>>(nodata)?.map(f64::to_bits),
            },
        })
    }

    pub fn format(&self) -> SampleFormat {
        match self {
            Dtype::U8 { .. } => SampleFormat::U8,
            Dtype::I8 { .. } => SampleFormat::I8,
            Dtype::U16 { .. } => SampleFormat::U16,
            Dtype::I16 { .. } => SampleFormat::I16,
            Dtype::U32 { .. } => SampleFormat::U32,
            Dtype::I32 { .. } => SampleFormat::I32,
            Dtype::F32 => SampleFormat::F32,
            Dtype::F64 => SampleFormat::F64,
            Dtype::I64 { .. } => SampleFormat::I64,
            Dtype::U64 { .. } => SampleFormat::U64,
            Dtype::CI16 { .. } => SampleFormat::CI16,
            Dtype::CI32 { .. } => SampleFormat::CI32,
            Dtype::CF32 { .. } => SampleFormat::CF32,
            Dtype::CF64 { .. } => SampleFormat::CF64,
        }
    }

    pub fn fits_f64(&self) -> bool {
        self.format().fits_f64()
    }

    pub fn declared_nodata(&self) -> Option<Nodata> {
        match *self {
            Dtype::U8 { nodata } => nodata.map(Nodata::from),
            Dtype::I8 { nodata } => nodata.map(Nodata::from),
            Dtype::U16 { nodata } => nodata.map(Nodata::from),
            Dtype::I16 { nodata } => nodata.map(Nodata::from),
            Dtype::U32 { nodata } => nodata.map(Nodata::from),
            Dtype::I32 { nodata } => nodata.map(Nodata::from),
            Dtype::F32 | Dtype::F64 => None,
            Dtype::I64 { nodata } => nodata.map(Nodata::from),
            Dtype::U64 { nodata } => nodata.map(Nodata::from),
            Dtype::CI16 { nodata_bits }
            | Dtype::CI32 { nodata_bits }
            | Dtype::CF32 { nodata_bits }
            | Dtype::CF64 { nodata_bits } => nodata_bits.map(f64::from_bits).map(Nodata::from),
        }
    }

    pub fn marks_absent_cells(&self) -> bool {
        self.format().is_float() || self.declared_nodata().is_some()
    }

    pub fn widens_losslessly_to(&self, wider: Dtype) -> bool {
        use SampleFormat::*;
        let formats = (self.format(), wider.format());
        let integer_pair = matches!(
            formats,
            (U8, U16 | I16 | U32 | I32) | (I8, I16 | I32) | (U16, U32 | I32) | (I16, I32)
        );
        let float_target = matches!(
            formats,
            (U8 | I8 | U16 | I16, F32) | (U8 | I8 | U16 | I16 | U32 | I32 | F32, F64)
        );
        float_target || (integer_pair && self.declared_nodata() == wider.declared_nodata())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Hash)]
pub enum ValueKind {
    Continuous,
    Categorical,
    Peak,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Hash)]
pub struct PerBand<T>(Vec<T>);

pub type BandKinds = PerBand<ValueKind>;
pub type BandDtypes = PerBand<Dtype>;

impl BandDtypes {
    pub fn copy_only(&self) -> Option<Dtype> {
        self.0.iter().copied().find(|dtype| !dtype.fits_f64())
    }
}

impl<T> From<T> for PerBand<T> {
    fn from(every_band: T) -> PerBand<T> {
        PerBand(vec![every_band])
    }
}

impl<T: Copy + PartialEq> PerBand<T> {
    pub fn from_bands(values: Vec<T>) -> PerBand<T> {
        let first = *values.first().expect("a raster has at least one band");
        if values.iter().all(|value| *value == first) {
            return PerBand::from(first);
        }
        PerBand(values)
    }

    pub fn band(&self, band: usize) -> T {
        match self.0.as_slice() {
            [every_band] => *every_band,
            values => values[band],
        }
    }

    pub fn fits(&self, bands: usize) -> bool {
        self.0.len() == 1 || self.0.len() == bands
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Hash)]
pub enum TensorDtype {
    F32,
}

// PartialOrd only because SetField needs it, the order means nothing
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Hash)]
pub enum Domain {
    System,
    Wgpu,
    Cuda,
}

/// preference-ordered set pattern for one caps field. `AtLeast` is an open
/// lower bound, for demands like "at least n bands" that have no ceiling to
/// enumerate. construct it only where the order means something
#[derive(Debug, Clone, PartialEq)]
pub enum SetField<T> {
    Any,
    OneOf(Vec<T>),
    AtLeast(T),
}

impl<T: PartialOrd + Clone> SetField<T> {
    pub fn one(v: T) -> Self {
        SetField::OneOf(vec![v])
    }

    pub fn intersect(&self, other: &Self) -> Self {
        match (self, other) {
            (SetField::Any, o) => o.clone(),
            (s, SetField::Any) => s.clone(),
            (SetField::OneOf(a), SetField::OneOf(b)) => {
                SetField::OneOf(a.iter().filter(|v| b.contains(v)).cloned().collect())
            }
            (SetField::AtLeast(a), SetField::AtLeast(b)) => {
                SetField::AtLeast(if a >= b { a.clone() } else { b.clone() })
            }
            (SetField::AtLeast(n), SetField::OneOf(vs))
            | (SetField::OneOf(vs), SetField::AtLeast(n)) => {
                SetField::OneOf(vs.iter().filter(|v| *v >= n).cloned().collect())
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        matches!(self, SetField::OneOf(v) if v.is_empty())
    }

    /// a bound nothing narrowed to concrete offers fixates to the bound itself
    fn fixate(&self) -> Option<T> {
        match self {
            SetField::Any => None,
            SetField::OneOf(v) => v.first().cloned(),
            SetField::AtLeast(n) => Some(n.clone()),
        }
    }
}

/// inclusive resolution range in ground units per pixel, `ANY` = unconstrained
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ResRange {
    pub min: f64,
    pub max: f64,
}

impl ResRange {
    pub const ANY: ResRange = ResRange {
        min: 0.0,
        max: f64::INFINITY,
    };

    pub fn at_least(min: f64) -> Self {
        ResRange {
            min,
            max: f64::INFINITY,
        }
    }

    pub fn intersect(&self, other: &Self) -> Self {
        ResRange {
            min: self.min.max(other.min),
            max: self.max.min(other.max),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.min > self.max
    }

    pub fn contains(&self, r: f64) -> bool {
        r >= self.min && r <= self.max
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct RasterPattern {
    pub dtypes: SetField<BandDtypes>,
    pub bands: SetField<u16>,
    pub crs: SetField<Crs>,
    pub resolution: ResRange,
    pub chunk_px: SetField<u32>,
    pub value_kinds: SetField<BandKinds>,
    pub masked: SetField<bool>,
}

impl Default for RasterPattern {
    fn default() -> Self {
        RasterPattern {
            dtypes: SetField::Any,
            bands: SetField::Any,
            crs: SetField::Any,
            resolution: ResRange::ANY,
            chunk_px: SetField::Any,
            value_kinds: SetField::Any,
            masked: SetField::one(false),
        }
    }
}

impl RasterPattern {
    pub fn intersect(&self, other: &Self) -> Self {
        RasterPattern {
            dtypes: self.dtypes.intersect(&other.dtypes),
            bands: self.bands.intersect(&other.bands),
            crs: self.crs.intersect(&other.crs),
            resolution: self.resolution.intersect(&other.resolution),
            chunk_px: self.chunk_px.intersect(&other.chunk_px),
            value_kinds: self.value_kinds.intersect(&other.value_kinds),
            masked: self.masked.intersect(&other.masked),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.dtypes.is_empty()
            || self.bands.is_empty()
            || self.crs.is_empty()
            || self.resolution.is_empty()
            || self.chunk_px.is_empty()
            || self.value_kinds.is_empty()
            || self.masked.is_empty()
    }
}

/// negotiation-time pattern over point cloud link caps. resolution is the
/// thinning ladder bound, chunk tiling works exactly as for rasters
#[derive(Debug, Clone, PartialEq)]
pub struct PointPattern {
    pub crs: SetField<Crs>,
    pub resolution: ResRange,
    pub chunk_px: SetField<u32>,
}

impl Default for PointPattern {
    fn default() -> Self {
        PointPattern {
            crs: SetField::Any,
            resolution: ResRange::ANY,
            chunk_px: SetField::Any,
        }
    }
}

impl PointPattern {
    pub fn intersect(&self, other: &Self) -> Self {
        PointPattern {
            crs: self.crs.intersect(&other.crs),
            resolution: self.resolution.intersect(&other.resolution),
            chunk_px: self.chunk_px.intersect(&other.chunk_px),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.crs.is_empty() || self.resolution.is_empty() || self.chunk_px.is_empty()
    }
}

/// negotiation-time pattern over vector link caps. resolution is the
/// simplification ladder bound, chunk tiling works exactly as for rasters
#[derive(Debug, Clone, PartialEq)]
pub struct VectorPattern {
    pub crs: SetField<Crs>,
    pub resolution: ResRange,
    pub chunk_px: SetField<u32>,
}

impl Default for VectorPattern {
    fn default() -> Self {
        VectorPattern {
            crs: SetField::Any,
            resolution: ResRange::ANY,
            chunk_px: SetField::Any,
        }
    }
}

impl VectorPattern {
    pub fn intersect(&self, other: &Self) -> Self {
        VectorPattern {
            crs: self.crs.intersect(&other.crs),
            resolution: self.resolution.intersect(&other.resolution),
            chunk_px: self.chunk_px.intersect(&other.chunk_px),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.crs.is_empty() || self.resolution.is_empty() || self.chunk_px.is_empty()
    }
}

/// negotiation-time pattern over tensor link caps. channels is the CHW
/// channel count, chunk tiling works exactly as for rasters and carries a
/// model's input size when one is on the link
#[derive(Debug, Clone, PartialEq)]
pub struct TensorPattern {
    pub dtype: SetField<TensorDtype>,
    pub channels: SetField<u16>,
    pub crs: SetField<Crs>,
    pub resolution: ResRange,
    pub chunk_px: SetField<u32>,
    pub domain: SetField<Domain>,
}

impl Default for TensorPattern {
    fn default() -> Self {
        TensorPattern {
            dtype: SetField::Any,
            channels: SetField::Any,
            crs: SetField::Any,
            resolution: ResRange::ANY,
            chunk_px: SetField::Any,
            domain: SetField::one(Domain::System),
        }
    }
}

impl TensorPattern {
    pub fn intersect(&self, other: &Self) -> Self {
        TensorPattern {
            dtype: self.dtype.intersect(&other.dtype),
            channels: self.channels.intersect(&other.channels),
            crs: self.crs.intersect(&other.crs),
            resolution: self.resolution.intersect(&other.resolution),
            chunk_px: self.chunk_px.intersect(&other.chunk_px),
            domain: self.domain.intersect(&other.domain),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.dtype.is_empty()
            || self.channels.is_empty()
            || self.crs.is_empty()
            || self.resolution.is_empty()
            || self.chunk_px.is_empty()
            || self.domain.is_empty()
    }
}

/// caps pattern, one alternative per kind. cross-kind intersection is
/// empty: a link has one kind
#[derive(Debug, Clone, PartialEq)]
pub enum CapsPattern {
    Raster(RasterPattern),
    PointCloud(PointPattern),
    Vector(VectorPattern),
    Tensor(TensorPattern),
}

/// the fields every caps kind shares, the cross-kind projection surface of
/// a `Derived` constraint whose output kind differs from its input. planes
/// is the plane count where the kind has one (raster bands, tensor
/// channels), `Any` elsewhere, so a band demand can narrow a channel count
/// and vice versa
struct CommonFields {
    crs: SetField<Crs>,
    resolution: ResRange,
    chunk_px: SetField<u32>,
    planes: SetField<u16>,
}

impl CapsPattern {
    pub fn intersect(&self, other: &Self) -> Option<Self> {
        match (self, other) {
            (CapsPattern::Raster(a), CapsPattern::Raster(b)) => {
                let r = a.intersect(b);
                (!r.is_empty()).then_some(CapsPattern::Raster(r))
            }
            (CapsPattern::PointCloud(a), CapsPattern::PointCloud(b)) => {
                let p = a.intersect(b);
                (!p.is_empty()).then_some(CapsPattern::PointCloud(p))
            }
            (CapsPattern::Vector(a), CapsPattern::Vector(b)) => {
                let v = a.intersect(b);
                (!v.is_empty()).then_some(CapsPattern::Vector(v))
            }
            (CapsPattern::Tensor(a), CapsPattern::Tensor(b)) => {
                let t = a.intersect(b);
                (!t.is_empty()).then_some(CapsPattern::Tensor(t))
            }
            _ => None,
        }
    }

    pub fn is_empty(&self) -> bool {
        match self {
            CapsPattern::Raster(r) => r.is_empty(),
            CapsPattern::PointCloud(p) => p.is_empty(),
            CapsPattern::Vector(v) => v.is_empty(),
            CapsPattern::Tensor(t) => t.is_empty(),
        }
    }

    fn empty_fields(&self) -> Vec<&'static str> {
        let fields = match self {
            CapsPattern::Raster(r) => vec![
                ("dtypes", r.dtypes.is_empty()),
                ("bands", r.bands.is_empty()),
                ("crs", r.crs.is_empty()),
                ("resolution", r.resolution.is_empty()),
                ("chunk_px", r.chunk_px.is_empty()),
                ("value_kinds", r.value_kinds.is_empty()),
                ("masked", r.masked.is_empty()),
            ],
            CapsPattern::PointCloud(p) => vec![
                ("crs", p.crs.is_empty()),
                ("resolution", p.resolution.is_empty()),
                ("chunk_px", p.chunk_px.is_empty()),
            ],
            CapsPattern::Vector(v) => vec![
                ("crs", v.crs.is_empty()),
                ("resolution", v.resolution.is_empty()),
                ("chunk_px", v.chunk_px.is_empty()),
            ],
            CapsPattern::Tensor(t) => vec![
                ("dtype", t.dtype.is_empty()),
                ("channels", t.channels.is_empty()),
                ("crs", t.crs.is_empty()),
                ("resolution", t.resolution.is_empty()),
                ("chunk_px", t.chunk_px.is_empty()),
                ("domain", t.domain.is_empty()),
            ],
        };
        fields
            .into_iter()
            .filter(|(_, empty)| *empty)
            .map(|(name, _)| name)
            .collect()
    }

    fn common(&self) -> CommonFields {
        match self {
            CapsPattern::Raster(r) => CommonFields {
                crs: r.crs.clone(),
                resolution: r.resolution,
                chunk_px: r.chunk_px.clone(),
                planes: r.bands.clone(),
            },
            CapsPattern::PointCloud(p) => CommonFields {
                crs: p.crs.clone(),
                resolution: p.resolution,
                chunk_px: p.chunk_px.clone(),
                planes: SetField::Any,
            },
            CapsPattern::Vector(v) => CommonFields {
                crs: v.crs.clone(),
                resolution: v.resolution,
                chunk_px: v.chunk_px.clone(),
                planes: SetField::Any,
            },
            CapsPattern::Tensor(t) => CommonFields {
                crs: t.crs.clone(),
                resolution: t.resolution,
                chunk_px: t.chunk_px.clone(),
                planes: t.channels.clone(),
            },
        }
    }

    /// intersect the masked common fields from `from` onto this pattern,
    /// keeping kind-specific fields untouched
    fn project_common(&self, from: &CommonFields, mask: FieldMask) -> CapsPattern {
        let mut out = self.clone();
        match &mut out {
            CapsPattern::Raster(r) => {
                if mask.crs {
                    r.crs = r.crs.intersect(&from.crs);
                }
                if mask.resolution {
                    r.resolution = r.resolution.intersect(&from.resolution);
                }
                if mask.chunk_px {
                    r.chunk_px = r.chunk_px.intersect(&from.chunk_px);
                }
                if mask.bands {
                    r.bands = r.bands.intersect(&from.planes);
                }
            }
            CapsPattern::PointCloud(p) => {
                if mask.crs {
                    p.crs = p.crs.intersect(&from.crs);
                }
                if mask.resolution {
                    p.resolution = p.resolution.intersect(&from.resolution);
                }
                if mask.chunk_px {
                    p.chunk_px = p.chunk_px.intersect(&from.chunk_px);
                }
            }
            CapsPattern::Vector(v) => {
                if mask.crs {
                    v.crs = v.crs.intersect(&from.crs);
                }
                if mask.resolution {
                    v.resolution = v.resolution.intersect(&from.resolution);
                }
                if mask.chunk_px {
                    v.chunk_px = v.chunk_px.intersect(&from.chunk_px);
                }
            }
            CapsPattern::Tensor(t) => {
                if mask.crs {
                    t.crs = t.crs.intersect(&from.crs);
                }
                if mask.resolution {
                    t.resolution = t.resolution.intersect(&from.resolution);
                }
                if mask.chunk_px {
                    t.chunk_px = t.chunk_px.intersect(&from.chunk_px);
                }
                if mask.bands {
                    t.channels = t.channels.intersect(&from.planes);
                }
            }
        }
        out
    }
}

/// preference-ordered alternatives, the negotiation vocabulary
#[derive(Debug, Clone, PartialEq)]
pub struct CapsSet {
    pub alternatives: Vec<CapsPattern>,
}

impl CapsSet {
    pub fn one(p: CapsPattern) -> Self {
        CapsSet {
            alternatives: vec![p],
        }
    }

    pub fn any_raster() -> Self {
        CapsSet::one(CapsPattern::Raster(RasterPattern::default()))
    }

    pub fn any_vector() -> Self {
        CapsSet::one(CapsPattern::Vector(VectorPattern::default()))
    }

    /// unconstrained across every kind, the solver's link seed
    pub fn any() -> Self {
        CapsSet {
            alternatives: vec![
                CapsPattern::Raster(RasterPattern {
                    masked: SetField::Any,
                    ..RasterPattern::default()
                }),
                CapsPattern::PointCloud(PointPattern::default()),
                CapsPattern::Vector(VectorPattern::default()),
                CapsPattern::Tensor(TensorPattern {
                    domain: SetField::Any,
                    ..TensorPattern::default()
                }),
            ],
        }
    }

    pub fn intersect(&self, other: &Self) -> Self {
        let mut alternatives = Vec::new();
        for a in &self.alternatives {
            for b in &other.alternatives {
                if let Some(r) = a.intersect(b)
                    && !alternatives.contains(&r)
                {
                    alternatives.push(r);
                }
            }
        }
        CapsSet { alternatives }
    }

    pub fn is_empty(&self) -> bool {
        self.alternatives.is_empty()
    }

    pub fn fixate(&self) -> Option<Caps> {
        match self.alternatives.first()? {
            CapsPattern::Raster(first) => Some(Caps::Raster(RasterCaps {
                dtypes: first
                    .dtypes
                    .fixate()
                    .unwrap_or_else(|| BandDtypes::from(Dtype::F64)),
                bands: first.bands.fixate().unwrap_or(1),
                crs: first.crs.fixate()?,
                resolution: first.resolution,
                chunk_px: first.chunk_px.fixate().unwrap_or(256),
                value_kinds: first
                    .value_kinds
                    .fixate()
                    .unwrap_or_else(|| BandKinds::from(ValueKind::Continuous)),
                masked: first.masked.fixate().unwrap_or(false),
            })),
            CapsPattern::PointCloud(first) => Some(Caps::PointCloud(PointCaps {
                crs: first.crs.fixate()?,
                resolution: first.resolution,
                chunk_px: first.chunk_px.fixate().unwrap_or(256),
            })),
            CapsPattern::Vector(first) => Some(Caps::Vector(VectorCaps {
                crs: first.crs.fixate()?,
                resolution: first.resolution,
                chunk_px: first.chunk_px.fixate().unwrap_or(256),
            })),
            CapsPattern::Tensor(first) => Some(Caps::Tensor(TensorCaps {
                dtype: first.dtype.fixate().unwrap_or(TensorDtype::F32),
                channels: first.channels.fixate().unwrap_or(1),
                crs: first.crs.fixate()?,
                resolution: first.resolution,
                chunk_px: first.chunk_px.fixate().unwrap_or(256),
                domain: first.domain.fixate().unwrap_or(Domain::System),
            })),
        }
    }
}

/// fixed per-link caps handed to elements after the solve
#[derive(Debug, Clone, PartialEq)]
pub enum Caps {
    Raster(RasterCaps),
    PointCloud(PointCaps),
    Vector(VectorCaps),
    Tensor(TensorCaps),
}

#[derive(Debug, Clone, PartialEq)]
pub struct RasterCaps {
    pub dtypes: BandDtypes,
    pub bands: u16,
    pub crs: Crs,
    pub resolution: ResRange,
    pub chunk_px: u32,
    pub value_kinds: BandKinds,
    pub masked: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PointCaps {
    pub crs: Crs,
    pub resolution: ResRange,
    pub chunk_px: u32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct VectorCaps {
    pub crs: Crs,
    pub resolution: ResRange,
    pub chunk_px: u32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TensorCaps {
    pub dtype: TensorDtype,
    pub channels: u16,
    pub crs: Crs,
    pub resolution: ResRange,
    pub chunk_px: u32,
    pub domain: Domain,
}

impl Caps {
    /// panics on a non-raster link, negotiation guarantees an element's kind
    pub fn raster(&self) -> &RasterCaps {
        match self {
            Caps::Raster(r) => r,
            other => panic!("expected raster caps, got {other:?}"),
        }
    }

    /// panics on a non-point link, negotiation guarantees an element's kind
    pub fn point(&self) -> &PointCaps {
        match self {
            Caps::PointCloud(p) => p,
            other => panic!("expected point cloud caps, got {other:?}"),
        }
    }

    /// panics on a non-vector link, negotiation guarantees an element's kind
    pub fn vector(&self) -> &VectorCaps {
        match self {
            Caps::Vector(v) => v,
            other => panic!("expected vector caps, got {other:?}"),
        }
    }

    /// panics on a non-tensor link, negotiation guarantees an element's kind
    pub fn tensor(&self) -> &TensorCaps {
        match self {
            Caps::Tensor(t) => t,
            other => panic!("expected tensor caps, got {other:?}"),
        }
    }

    pub fn crs(&self) -> &Crs {
        match self {
            Caps::Raster(r) => &r.crs,
            Caps::PointCloud(p) => &p.crs,
            Caps::Vector(v) => &v.crs,
            Caps::Tensor(t) => &t.crs,
        }
    }

    pub fn chunk_px(&self) -> u32 {
        match self {
            Caps::Raster(r) => r.chunk_px,
            Caps::PointCloud(p) => p.chunk_px,
            Caps::Vector(v) => v.chunk_px,
            Caps::Tensor(t) => t.chunk_px,
        }
    }

    /// these caps as a single-alternative pattern for downstream derivation
    pub fn pattern(&self) -> CapsPattern {
        match self {
            Caps::Raster(r) => CapsPattern::Raster(RasterPattern {
                dtypes: SetField::one(r.dtypes.clone()),
                bands: SetField::one(r.bands),
                crs: SetField::one(r.crs.clone()),
                resolution: r.resolution,
                chunk_px: SetField::one(r.chunk_px),
                value_kinds: SetField::one(r.value_kinds.clone()),
                masked: SetField::one(r.masked),
            }),
            Caps::PointCloud(p) => CapsPattern::PointCloud(PointPattern {
                crs: SetField::one(p.crs.clone()),
                resolution: p.resolution,
                chunk_px: SetField::one(p.chunk_px),
            }),
            Caps::Vector(v) => CapsPattern::Vector(VectorPattern {
                crs: SetField::one(v.crs.clone()),
                resolution: v.resolution,
                chunk_px: SetField::one(v.chunk_px),
            }),
            Caps::Tensor(t) => CapsPattern::Tensor(TensorPattern {
                dtype: SetField::one(t.dtype),
                channels: SetField::one(t.channels),
                crs: SetField::one(t.crs.clone()),
                resolution: t.resolution,
                chunk_px: SetField::one(t.chunk_px),
                domain: SetField::one(t.domain),
            }),
        }
    }

    /// discriminates cache entries when a node's caps change across re-solves
    pub fn fingerprint(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::hash::DefaultHasher::new();
        match self {
            Caps::Raster(r) => {
                0u8.hash(&mut h);
                r.dtypes.hash(&mut h);
                r.bands.hash(&mut h);
                r.crs.hash(&mut h);
                r.chunk_px.hash(&mut h);
                r.resolution.min.to_bits().hash(&mut h);
                r.resolution.max.to_bits().hash(&mut h);
                r.value_kinds.hash(&mut h);
                r.masked.hash(&mut h);
            }
            Caps::PointCloud(p) => {
                1u8.hash(&mut h);
                p.crs.hash(&mut h);
                p.chunk_px.hash(&mut h);
                p.resolution.min.to_bits().hash(&mut h);
                p.resolution.max.to_bits().hash(&mut h);
            }
            Caps::Vector(v) => {
                2u8.hash(&mut h);
                v.crs.hash(&mut h);
                v.chunk_px.hash(&mut h);
                v.resolution.min.to_bits().hash(&mut h);
                v.resolution.max.to_bits().hash(&mut h);
            }
            Caps::Tensor(t) => {
                3u8.hash(&mut h);
                t.dtype.hash(&mut h);
                t.channels.hash(&mut h);
                t.crs.hash(&mut h);
                t.chunk_px.hash(&mut h);
                t.resolution.min.to_bits().hash(&mut h);
                t.resolution.max.to_bits().hash(&mut h);
                t.domain.hash(&mut h);
            }
        }
        h.finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FieldMask {
    pub dtypes: bool,
    pub bands: bool,
    pub crs: bool,
    pub resolution: bool,
    pub chunk_px: bool,
    pub value_kinds: bool,
    pub masked: bool,
}

impl FieldMask {
    pub const ALL: FieldMask = FieldMask {
        dtypes: true,
        bands: true,
        crs: true,
        resolution: true,
        chunk_px: true,
        value_kinds: true,
        masked: true,
    };

    pub fn without_crs_resolution() -> Self {
        FieldMask {
            crs: false,
            resolution: false,
            ..FieldMask::ALL
        }
    }
}

/// copy `from`'s masked fields onto `onto` by intersection, keep `onto`
/// elsewhere. across kinds only the common fields (crs, resolution, chunk
/// size) project, which is how a cross-kind `Derived` couples its links
pub fn mask_project(from: &CapsPattern, onto: &CapsPattern, mask: FieldMask) -> CapsPattern {
    match (from, onto) {
        (CapsPattern::Raster(f), CapsPattern::Raster(o)) => CapsPattern::Raster(RasterPattern {
            dtypes: if mask.dtypes {
                o.dtypes.intersect(&f.dtypes)
            } else {
                o.dtypes.clone()
            },
            bands: if mask.bands {
                o.bands.intersect(&f.bands)
            } else {
                o.bands.clone()
            },
            crs: if mask.crs {
                o.crs.intersect(&f.crs)
            } else {
                o.crs.clone()
            },
            resolution: if mask.resolution {
                o.resolution.intersect(&f.resolution)
            } else {
                o.resolution
            },
            chunk_px: if mask.chunk_px {
                o.chunk_px.intersect(&f.chunk_px)
            } else {
                o.chunk_px.clone()
            },
            value_kinds: if mask.value_kinds {
                o.value_kinds.intersect(&f.value_kinds)
            } else {
                o.value_kinds.clone()
            },
            masked: if mask.masked {
                o.masked.intersect(&f.masked)
            } else {
                o.masked.clone()
            },
        }),
        (from, onto) => onto.project_common(&from.common(), mask),
    }
}

pub fn meet(onto: &CapsSet, from: &CapsSet, coupling: Option<FieldMask>) -> CapsSet {
    let Some(mask) = coupling else {
        return onto.intersect(from);
    };
    let mut alternatives = Vec::new();
    for o in &onto.alternatives {
        for f in &from.alternatives {
            let met = mask_project(f, o, mask);
            if !met.is_empty() && !alternatives.contains(&met) {
                alternatives.push(met);
            }
        }
    }
    CapsSet { alternatives }
}

pub(crate) fn copy_only_dtype_not_listed(offer: &CapsSet, demand: &CapsSet) -> Option<Dtype> {
    let raster_dtypes = |pattern: &CapsPattern| match pattern {
        CapsPattern::Raster(RasterPattern {
            dtypes: SetField::OneOf(dtypes),
            ..
        }) => dtypes.clone(),
        _ => Vec::new(),
    };
    let listed: Vec<BandDtypes> = demand.alternatives.iter().flat_map(raster_dtypes).collect();
    offer
        .alternatives
        .iter()
        .flat_map(raster_dtypes)
        .filter(|dtypes| !listed.contains(dtypes))
        .find_map(|dtypes| dtypes.copy_only())
}

pub fn conflicting_fields(
    onto: &CapsSet,
    from: &CapsSet,
    coupling: Option<FieldMask>,
) -> Vec<&'static str> {
    let mask = coupling.unwrap_or(FieldMask::ALL);
    onto.alternatives
        .iter()
        .flat_map(move |o| {
            from.alternatives.iter().map(move |f| {
                if coupling.is_none() && std::mem::discriminant(o) != std::mem::discriminant(f) {
                    return vec!["kind"];
                }
                mask_project(f, o, mask).empty_fields()
            })
        })
        .min_by_key(Vec::len)
        .unwrap_or_default()
}

/// element-declared constraint over its input and output link caps
pub enum Constraint {
    /// source shape, no input
    Produces(CapsSet),
    /// pass-through transform, output equals input, optionally narrowed
    Identity(CapsSet),
    /// output derived from input: passthrough fields copy across, the
    /// override pattern pins the retargeted fields (a reproject pins crs).
    /// the output pattern's kind may differ from the input's, that is a
    /// cross-kind transform (a gridder takes points and makes a raster)
    Derived {
        input: CapsSet,
        passthrough: FieldMask,
        output: CapsPattern,
    },
    AnyOf(Vec<Constraint>),
}

fn union(sets: impl IntoIterator<Item = CapsSet>) -> CapsSet {
    let mut alternatives: Vec<CapsPattern> = Vec::new();
    for pattern in sets.into_iter().flat_map(|set| set.alternatives) {
        if !alternatives.contains(&pattern) {
            alternatives.push(pattern);
        }
    }
    CapsSet { alternatives }
}

impl Constraint {
    pub fn pinned_value_kind_and_dtype(
        input: CapsSet,
        value_kind: ValueKind,
        dtype: Dtype,
    ) -> Constraint {
        Constraint::Derived {
            input,
            passthrough: FieldMask {
                value_kinds: false,
                dtypes: false,
                ..FieldMask::ALL
            },
            output: CapsPattern::Raster(RasterPattern {
                value_kinds: SetField::one(BandKinds::from(value_kind)),
                dtypes: SetField::one(BandDtypes::from(dtype)),
                ..RasterPattern::default()
            }),
        }
    }

    pub fn passes_dtypes_through(&self) -> bool {
        match self {
            Constraint::Identity(_) => true,
            Constraint::Derived { passthrough, .. } => passthrough.dtypes,
            Constraint::AnyOf(members) => members.iter().all(Constraint::passes_dtypes_through),
            Constraint::Produces(_) => false,
        }
    }

    pub fn coupled_fields(&self) -> Option<FieldMask> {
        match self {
            Constraint::Derived { passthrough, .. } => Some(*passthrough),
            Constraint::Produces(_) | Constraint::Identity(_) => None,
            Constraint::AnyOf(members) => members.iter().map(Constraint::coupled_fields).try_fold(
                FieldMask::default(),
                |coupled, member| {
                    let member = member?;
                    Some(FieldMask {
                        dtypes: coupled.dtypes || member.dtypes,
                        bands: coupled.bands || member.bands,
                        crs: coupled.crs || member.crs,
                        resolution: coupled.resolution || member.resolution,
                        chunk_px: coupled.chunk_px || member.chunk_px,
                        value_kinds: coupled.value_kinds || member.value_kinds,
                        masked: coupled.masked || member.masked,
                    })
                },
            ),
        }
    }

    /// the set this constraint accepts on its input link
    pub fn input_set(&self) -> CapsSet {
        match self {
            Constraint::Produces(_) => CapsSet::any(),
            Constraint::Identity(set) => set.clone(),
            Constraint::Derived { input, .. } => input.clone(),
            Constraint::AnyOf(members) => union(members.iter().map(Constraint::input_set)),
        }
    }

    /// the set this constraint can put on its output link given the input set
    pub fn output_set(&self, input_link: &CapsSet) -> CapsSet {
        match self {
            Constraint::Produces(set) => set.clone(),
            Constraint::Identity(set) => input_link.intersect(set),
            Constraint::Derived {
                input,
                passthrough,
                output,
            } => {
                let narrowed = input_link.intersect(input);
                let alternatives = narrowed
                    .alternatives
                    .iter()
                    .map(|p| mask_project(p, output, *passthrough))
                    .collect();
                CapsSet { alternatives }
            }
            Constraint::AnyOf(members) => union(
                members
                    .iter()
                    .map(|member| member.output_set(&input_link.intersect(&member.input_set()))),
            ),
        }
    }

    /// narrow the input link from a pin on the output link, the backward sweep.
    /// only passthrough fields couple backward through a derived transform
    pub fn narrow_input(&self, input_link: &CapsSet, output_pin: &CapsSet) -> CapsSet {
        match self {
            Constraint::Produces(_) => input_link.clone(),
            Constraint::Identity(_) => input_link.intersect(output_pin),
            Constraint::Derived { passthrough, .. } => {
                let alternatives = input_link
                    .alternatives
                    .iter()
                    .filter_map(|inp| {
                        output_pin.alternatives.iter().find_map(|pin| {
                            let candidate = mask_project(pin, inp, *passthrough);
                            (!candidate.is_empty()).then_some(candidate)
                        })
                    })
                    .collect();
                CapsSet { alternatives }
            }
            Constraint::AnyOf(members) => union(members.iter().map(|member| {
                let accepted = member.input_set();
                let producible = member.output_set(&accepted);
                member.narrow_input(
                    &input_link.intersect(&accepted),
                    &output_pin.intersect(&producible),
                )
            })),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::hash::DefaultHasher;

    use super::*;

    const CUSTOM_LAMBERT_WKT: &str = r#"PROJCS["Custom Lambert",GEOGCS["WGS 84",DATUM["WGS_1984",SPHEROID["WGS 84",6378137,298.257223563]],PRIMEM["Greenwich",0],UNIT["degree",0.0174532925199433]],PROJECTION["Lambert_Conformal_Conic_2SP"],PARAMETER["standard_parallel_1",31.5],PARAMETER["standard_parallel_2",47.25],PARAMETER["latitude_of_origin",39],PARAMETER["central_meridian",-91.75],PARAMETER["false_easting",0],PARAMETER["false_northing",0],UNIT["metre",1]]"#;

    fn hash_of(crs: &Crs) -> u64 {
        let mut hasher = DefaultHasher::new();
        crs.hash(&mut hasher);
        hasher.finish()
    }

    #[test]
    fn geo_keys_take_the_crs_kind_from_the_epsg_registry() {
        assert_eq!(
            Crs::from_epsg(7844).unwrap().geo_keys().unwrap().unwrap(),
            GeoKeyDirectory::geographic(7844)
        );
        assert_eq!(
            Crs::from_epsg(4087).unwrap().geo_keys().unwrap().unwrap(),
            GeoKeyDirectory::projected(4087)
        );
        assert!(Crs::from_epsg(4978).unwrap().geo_keys().is_err());
    }

    #[test]
    fn crss_with_codes_are_equal_when_their_codes_are() {
        let named = Crs::parse("EPSG:32632").unwrap();
        let read = Crs::from_projicio(&create_coordinate_reference_system(32632).unwrap()).unwrap();
        assert_eq!(read.epsg(), Some(32632));
        assert_eq!(named, read);
        assert_eq!(hash_of(&named), hash_of(&read));
        assert_ne!(named, Crs::from_epsg(32633).unwrap());
    }

    #[test]
    fn a_deprecated_code_reads_as_its_one_replacement_where_gdal_imports_it() {
        // proj.db's deprecation table names EPSG:3857 the one replacement of EPSG:3785 and two for EPSG:4172
        assert_eq!(Crs::parse("EPSG:3785").unwrap().epsg(), Some(3857));
        assert_eq!(Crs::parse("EPSG:4172").unwrap().epsg(), Some(4172));
        assert_eq!(Crs::from_epsg(3785).unwrap().epsg(), Some(3785));
    }

    #[test]
    fn crss_without_codes_are_equal_when_their_definitions_are() {
        let first = Crs::parse(CUSTOM_LAMBERT_WKT).unwrap();
        let second = Crs::parse(CUSTOM_LAMBERT_WKT).unwrap();
        assert_eq!(first.epsg(), None);
        assert_eq!(first, second);
        assert_eq!(hash_of(&first), hash_of(&second));
        let other = Crs::parse(&CUSTOM_LAMBERT_WKT.replace("31.5", "30")).unwrap();
        assert_ne!(first, other);
    }

    #[test]
    fn a_crs_without_a_code_differs_from_the_coded_crs_it_matches() {
        // gdal labels a definition with a code only when the definition names one
        let mut crs = create_coordinate_reference_system(32632).unwrap();
        let iso19111::Crs::Projected(projected) = &mut crs else {
            panic!("EPSG:32632 is projected");
        };
        projected.identifiers.clear();
        let codeless = Crs::from_projicio(&crs).unwrap();
        assert_eq!(codeless.epsg(), None);
        assert_ne!(codeless, Crs::from_epsg(32632).unwrap());
    }

    #[test]
    fn each_input_form_parses() {
        let code = Crs::parse("epsg:3857").unwrap();
        assert_eq!(code.epsg(), Some(3857));
        assert_eq!(code.to_string(), "EPSG:3857");

        let wkt = Crs::parse(CUSTOM_LAMBERT_WKT).unwrap();
        assert_eq!(wkt.epsg(), None);
        assert_eq!(wkt.to_string(), "Custom Lambert");
        assert_eq!(wkt.transform_input(), wkt.definition());

        let projjson = Crs::parse(wkt.definition()).unwrap();
        assert_eq!(projjson.epsg(), None);
        assert_eq!(projjson.to_string(), "Custom Lambert");

        let proj_string = Crs::parse(
            "+proj=lcc +lat_1=31.5 +lat_2=47.25 +lat_0=39 +lon_0=-91.75 +datum=WGS84 +units=m +no_defs",
        )
        .unwrap();
        assert_eq!(proj_string.epsg(), None);
        let lambert = proj_string.projicio().unwrap();
        assert!(
            matches!(lambert, iso19111::Crs::Projected(_)),
            "{lambert:?}"
        );

        let wkt_with_code = Crs::parse(
            r#"GEOGCS["WGS 84",DATUM["WGS_1984",SPHEROID["WGS 84",6378137,298.257223563]],PRIMEM["Greenwich",0],UNIT["degree",0.0174532925199433],AUTHORITY["EPSG","4326"]]"#,
        )
        .unwrap();
        assert_eq!(wkt_with_code, Crs::wgs84());

        assert!(Crs::parse("EPSG:abc").is_err());
        assert!(Crs::parse("not a crs").is_err());
    }

    #[test]
    fn a_geotiff_without_geokeys_reads_as_one_whose_keys_give_only_the_raster_type() {
        let raster_type_only = GeoKeyDirectory {
            keys: vec![GeoKey {
                id: GT_RASTER_TYPE_KEY,
                value: GeoKeyValue::Short(RASTER_PIXEL_IS_AREA),
            }],
        };
        assert_eq!(
            Crs::from_geo_keys(&GeoKeyDirectory::default()).unwrap(),
            Crs::from_geo_keys(&raster_type_only).unwrap()
        );
    }

    #[test]
    fn a_compound_crs_keeps_its_horizontal_part() {
        let compound = create_coordinate_reference_system(5498).unwrap();
        let crs = Crs::without_epsg(&compound).unwrap();
        assert!(crs.is_geographic().unwrap());
        assert!(matches!(
            crs.projicio().unwrap(),
            iso19111::Crs::Geographic(_)
        ));
    }

    #[test]
    fn a_unit_has_its_length_in_metres() {
        let metres = |code| Crs::from_epsg(code).unwrap().metres_per_unit().unwrap();
        assert_eq!(metres(26919), 1.0);
        assert!((metres(2263) - 1200.0 / 3937.0).abs() < 1e-15);
        assert!((metres(4326) - 111_319.490_793_273_57).abs() < 1e-6);
        assert!(Crs::unreferenced().metres_per_unit().is_err());
    }

    #[test]
    fn a_compound_epsg_code_keeps_its_horizontal_code() {
        let nad83 = Crs::from_epsg(4269).unwrap();
        assert_eq!(Crs::from_epsg(5498).unwrap().epsg(), Some(4269));
        assert_eq!(Crs::parse("EPSG:5498").unwrap(), nad83);
        assert_eq!(Crs::parse("EPSG:4269+5703").unwrap(), nad83);
        assert!(Crs::parse("EPSG:4269+4326").is_err());
    }

    #[test]
    fn geo_keys_of_a_crs_without_a_code_read_back_to_the_same_crs() {
        let crs = Crs::parse(CUSTOM_LAMBERT_WKT).unwrap();
        let keys = crs.geo_keys().unwrap().unwrap();
        assert_eq!(keys.epsg(), None);
        let back = Crs::from_geo_keys(&keys).unwrap();
        assert_eq!(back.epsg(), None);
        let (written, read) = (crs.projicio().unwrap(), back.projicio().unwrap());
        assert!(
            written.is_equivalent_to(&read, iso19111::Criterion::Equivalent),
            "{written:?} read back as {read:?}"
        );
    }

    #[test]
    fn esri_wkt_takes_the_epsg_code_of_its_root_not_of_its_geogcs() {
        let custom = r#"PROJCS["Custom_TM",GEOGCS["WGS 84",DATUM["WGS_1984",SPHEROID["WGS 84",6378137,298.257223563,AUTHORITY["EPSG","7030"]],AUTHORITY["EPSG","6326"]],PRIMEM["Greenwich",0],UNIT["degree",0.0174532925199433],AUTHORITY["EPSG","4326"]],PROJECTION["Transverse_Mercator"],PARAMETER["latitude_of_origin",0],PARAMETER["central_meridian",15.3],PARAMETER["scale_factor",0.9996],PARAMETER["false_easting",123456],PARAMETER["false_northing",0],UNIT["metre",1]]"#;
        let crs = Crs::from_esri_wkt(custom).unwrap();
        assert_eq!(crs.epsg(), None);
        assert!(!crs.is_geographic().unwrap());
        let coded = custom.replace(
            r#"UNIT["metre",1]]"#,
            r#"UNIT["metre",1],AUTHORITY["EPSG","32633"]]"#,
        );
        assert_eq!(Crs::from_esri_wkt(&coded).unwrap().epsg(), Some(32633));
    }
}
