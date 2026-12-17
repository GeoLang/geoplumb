use std::io::{Seek, SeekFrom, Write};

use projicio_core::iso19111::CfAttributeValue;
use terrano_core::{Nodata, SampleFormat, TypedBand};

use crate::bands::nodata_bytes;
use crate::caps::{Dtype, gdal_type_name};
use crate::elements::cf_grid::{CF_CONVENTIONS, CfAxis, CfGrid, band_variable_name};
use crate::engine::Engine;
use crate::error::{Error, Result};
use crate::export::{GeoreferencedGrid, OutputCells};
use crate::graph::NodeId;
use crate::window::TimeInterval;

#[derive(Clone, Copy)]
enum ClassicFormat {
    Cdf2,
    Cdf5,
}

#[derive(Clone, Copy)]
enum NcType {
    Byte = 1,
    Char = 2,
    Short = 3,
    Int = 4,
    Float = 5,
    Double = 6,
    UByte = 7,
    UShort = 8,
    UInt = 9,
    Int64 = 10,
    UInt64 = 11,
}

struct StoredType {
    nc_type: NcType,
    unsigned_attribute: Option<&'static str>,
    // netcdf.h NC_FILL_SHORT to NC_FILL_UINT64, and bytes have no default by convention
    default_fill: Option<Nodata>,
}

impl StoredType {
    fn of(format: SampleFormat, file_format: ClassicFormat) -> Result<StoredType> {
        let float = |value| Some(Nodata::F64(value));
        let (nc_type, unsigned_attribute, default_fill) = match (format, file_format) {
            (SampleFormat::U8, ClassicFormat::Cdf2) => (NcType::Byte, Some("true"), None),
            (SampleFormat::U8, ClassicFormat::Cdf5) => (NcType::UByte, None, None),
            // gdal reads a byte variable without _Unsigned as unsigned
            (SampleFormat::I8, _) => (NcType::Byte, Some("false"), None),
            // NC_FILL_SHORT read as unsigned
            (SampleFormat::U16, ClassicFormat::Cdf2) => {
                (NcType::Short, Some("true"), float(32769.0))
            }
            (SampleFormat::U16, ClassicFormat::Cdf5) => (NcType::UShort, None, float(65535.0)),
            (SampleFormat::I16, _) => (NcType::Short, None, float(-32767.0)),
            (SampleFormat::U32, _) => (NcType::UInt, None, float(4294967295.0)),
            (SampleFormat::I32, _) => (NcType::Int, None, float(-2147483647.0)),
            (SampleFormat::F32, _) => (NcType::Float, None, None),
            (SampleFormat::F64, _) => (NcType::Double, None, None),
            (SampleFormat::I64, _) => (NcType::Int64, None, Some(Nodata::I64(i64::MIN + 2))),
            (SampleFormat::U64, _) => (NcType::UInt64, None, Some(Nodata::U64(u64::MAX - 1))),
            (
                SampleFormat::CI16 | SampleFormat::CI32 | SampleFormat::CF32 | SampleFormat::CF64,
                _,
            ) => {
                return Err(Error::Write(format!(
                    "netcdf has no {} variables",
                    gdal_type_name(format)
                )));
            }
        };
        Ok(StoredType {
            nc_type,
            unsigned_attribute,
            default_fill,
        })
    }
}

fn big_endian_nodata(format: SampleFormat, nodata: Nodata) -> Vec<u8> {
    let mut bytes = nodata_bytes(format, nodata).expect("the nodata is a value of the format");
    bytes.reverse();
    bytes
}

struct Attribute {
    name: String,
    nc_type: NcType,
    length: usize,
    bytes: Vec<u8>,
}

impl Attribute {
    fn text(name: &str, text: &str) -> Attribute {
        Attribute {
            name: name.into(),
            nc_type: NcType::Char,
            length: text.len(),
            bytes: text.into(),
        }
    }

    fn fill_value(dtype: Dtype, nc_type: NcType) -> Option<Attribute> {
        let nodata = match dtype.format().is_float() {
            true => Nodata::F64(f64::NAN),
            false => dtype.declared_nodata()?,
        };
        Some(Attribute {
            name: "_FillValue".into(),
            nc_type,
            length: 1,
            bytes: big_endian_nodata(dtype.format(), nodata),
        })
    }
}

struct Variable {
    name: String,
    dimensions: Vec<usize>,
    attributes: Vec<Attribute>,
    nc_type: NcType,
    byte_count: u64,
    begin: u64,
}

impl Variable {
    fn stored_bytes(&self) -> u64 {
        self.byte_count.next_multiple_of(4)
    }

    fn coordinate(axis: &CfAxis, dimension: usize) -> Variable {
        Variable {
            name: axis.name.into(),
            dimensions: vec![dimension],
            attributes: vec![
                Attribute::text("standard_name", axis.standard_name),
                Attribute::text("units", &axis.units),
            ],
            nc_type: NcType::Double,
            byte_count: (axis.coordinates.len() * size_of::<f64>()) as u64,
            begin: 0,
        }
    }

    fn grid_mapping(cf_grid: &CfGrid) -> Variable {
        let attributes = cf_grid
            .grid_mapping
            .iter()
            .map(|(name, value)| match value {
                CfAttributeValue::Text(text) => Attribute::text(name, text),
                CfAttributeValue::Numbers(numbers) => Attribute {
                    name: name.clone(),
                    nc_type: NcType::Double,
                    length: numbers.len(),
                    bytes: numbers.iter().flat_map(|n| n.to_be_bytes()).collect(),
                },
            })
            .collect();
        Variable {
            name: cf_grid.grid_mapping_name.clone(),
            dimensions: Vec::new(),
            attributes,
            nc_type: NcType::Char,
            byte_count: 1,
            begin: 0,
        }
    }
}

struct Header {
    format: ClassicFormat,
    bytes: Vec<u8>,
}

impl Header {
    fn count(&mut self, count: usize) {
        match self.format {
            ClassicFormat::Cdf2 => self.bytes.extend((count as u32).to_be_bytes()),
            ClassicFormat::Cdf5 => self.bytes.extend((count as u64).to_be_bytes()),
        }
    }

    fn tag(&mut self, tag: u32) {
        self.bytes.extend(tag.to_be_bytes());
    }

    fn padded(&mut self, bytes: &[u8]) {
        self.bytes.extend(bytes);
        self.bytes.resize(self.bytes.len().next_multiple_of(4), 0);
    }

    fn name(&mut self, name: &str) {
        self.count(name.len());
        self.padded(name.as_bytes());
    }

    fn attributes(&mut self, attributes: &[Attribute]) {
        const ATTRIBUTE_LIST: u32 = 0x0c;
        self.tag(ATTRIBUTE_LIST);
        self.count(attributes.len());
        for attribute in attributes {
            self.name(&attribute.name);
            self.tag(attribute.nc_type as u32);
            self.count(attribute.length);
            self.padded(&attribute.bytes);
        }
    }

    fn encode(
        format: ClassicFormat,
        dimensions: &[&CfAxis],
        attributes: &[Attribute],
        variables: &[Variable],
    ) -> Vec<u8> {
        const DIMENSION_LIST: u32 = 0x0a;
        const VARIABLE_LIST: u32 = 0x0b;
        const NO_RECORDS: usize = 0;
        let version = match format {
            ClassicFormat::Cdf2 => 2,
            ClassicFormat::Cdf5 => 5,
        };
        let mut header = Header {
            format,
            bytes: vec![b'C', b'D', b'F', version],
        };
        header.count(NO_RECORDS);
        header.tag(DIMENSION_LIST);
        header.count(dimensions.len());
        for dimension in dimensions {
            header.name(dimension.name);
            header.count(dimension.coordinates.len());
        }
        header.attributes(attributes);
        header.tag(VARIABLE_LIST);
        header.count(variables.len());
        for variable in variables {
            header.name(&variable.name);
            header.count(variable.dimensions.len());
            for &dimension in &variable.dimensions {
                header.count(dimension);
            }
            header.attributes(&variable.attributes);
            header.tag(variable.nc_type as u32);
            header.count(variable.stored_bytes() as usize);
            header.bytes.extend(variable.begin.to_be_bytes());
        }
        header.bytes
    }
}

fn big_endian_bytes(band: &TypedBand) -> Vec<u8> {
    match band {
        TypedBand::U8 { samples, .. } => samples.values().to_vec(),
        TypedBand::I8 { samples, .. } => bytes_of(samples.values(), |v| v.to_be_bytes()),
        TypedBand::U16 { samples, .. } => bytes_of(samples.values(), |v| v.to_be_bytes()),
        TypedBand::I16 { samples, .. } => bytes_of(samples.values(), |v| v.to_be_bytes()),
        TypedBand::U32 { samples, .. } => bytes_of(samples.values(), |v| v.to_be_bytes()),
        TypedBand::I32 { samples, .. } => bytes_of(samples.values(), |v| v.to_be_bytes()),
        TypedBand::F32(samples) => bytes_of(samples.values(), |v| v.to_be_bytes()),
        TypedBand::F64(raster) => bytes_of(raster.data(), |v| v.to_be_bytes()),
        TypedBand::I64 { samples, .. } => bytes_of(samples.values(), |v| v.to_be_bytes()),
        TypedBand::U64 { samples, .. } => bytes_of(samples.values(), |v| v.to_be_bytes()),
        TypedBand::CI16 { .. }
        | TypedBand::CI32 { .. }
        | TypedBand::CF32 { .. }
        | TypedBand::CF64 { .. } => {
            unreachable!("StoredType::of refuses complex bands before a strip is read")
        }
    }
}

fn bytes_of<T: Copy, const N: usize>(values: &[T], encode: impl Fn(T) -> [u8; N]) -> Vec<u8> {
    values.iter().flat_map(|&value| encode(value)).collect()
}

fn refuse_default_fill(
    band: usize,
    dtype: Dtype,
    cell_bytes: &[u8],
    file_format: ClassicFormat,
) -> Result<()> {
    let (None, Some(default_fill)) = (
        dtype.declared_nodata(),
        StoredType::of(dtype.format(), file_format)?.default_fill,
    ) else {
        return Ok(());
    };
    let fill_bytes = big_endian_nodata(dtype.format(), default_fill);
    if cell_bytes
        .chunks_exact(fill_bytes.len())
        .any(|cell| cell == fill_bytes)
    {
        return Err(Error::Write(format!(
            "band {} has no nodata value and a cell of {default_fill}, which netcdf readers take \
             as missing in a {} variable without a _FillValue, so give it a nodata value or \
             another dtype",
            band + 1,
            dtype.format().name()
        )));
    }
    Ok(())
}

pub async fn write_netcdf<W: Write + Seek>(
    engine: &Engine,
    node: NodeId,
    georeferenced: impl Into<GeoreferencedGrid>,
    time: Option<TimeInterval>,
    writer: &mut W,
) -> Result<()> {
    // cdf-2 stores a dimension as a signed 32 bit integer and a variable's size as an unsigned one
    const LARGEST_CDF2_DIMENSION: usize = i32::MAX as usize;
    const LARGEST_CDF2_VARIABLE: u64 = u32::MAX as u64 - 3;
    let georeferenced = georeferenced.into();
    let cells = OutputCells::new(engine, node, georeferenced.grid, time)?;
    cells.refuse_palette("netcdf")?;
    let cf_grid = CfGrid::new(&georeferenced, &cells.caps.crs)?;
    let (columns, rows) = (cells.grid.cols, cells.grid.rows);
    let bands: Vec<Dtype> = (0..usize::from(cells.caps.bands))
        .map(|band| cells.caps.dtypes.band(band))
        .collect();
    let byte_count_of =
        |dtype: &Dtype| columns as u64 * rows as u64 * u64::from(dtype.format().bits() / 8);
    // gdal 3.13 opens no cdf-5 file by its name, so a file is cdf-5 only where cdf-2 cannot hold it
    let fits_cdf2 = columns.max(rows) <= LARGEST_CDF2_DIMENSION
        && bands.iter().all(|dtype| {
            !matches!(
                dtype.format(),
                SampleFormat::U32 | SampleFormat::I64 | SampleFormat::U64
            ) && byte_count_of(dtype) <= LARGEST_CDF2_VARIABLE
        });
    let format = match fits_cdf2 {
        true => ClassicFormat::Cdf2,
        false => ClassicFormat::Cdf5,
    };
    let (y_dimension, x_dimension) = (0, 1);
    let mut variables = vec![
        Variable::grid_mapping(&cf_grid),
        Variable::coordinate(&cf_grid.y, y_dimension),
        Variable::coordinate(&cf_grid.x, x_dimension),
    ];
    for (band, dtype) in bands.iter().enumerate() {
        let StoredType {
            nc_type,
            unsigned_attribute,
            ..
        } = StoredType::of(dtype.format(), format)?;
        let mut attributes = vec![Attribute::text("grid_mapping", &cf_grid.grid_mapping_name)];
        attributes.extend(Attribute::fill_value(*dtype, nc_type));
        attributes.extend(unsigned_attribute.map(|value| Attribute::text("_Unsigned", value)));
        variables.push(Variable {
            name: band_variable_name(band),
            dimensions: vec![y_dimension, x_dimension],
            attributes,
            nc_type,
            byte_count: byte_count_of(dtype),
            begin: 0,
        });
    }
    let attributes = [Attribute::text("Conventions", CF_CONVENTIONS)];
    let dimensions = [&cf_grid.y, &cf_grid.x];
    let mut next_begin = Header::encode(format, &dimensions, &attributes, &variables).len() as u64;
    for variable in &mut variables {
        variable.begin = next_begin;
        next_begin += variable.stored_bytes();
    }
    let failed = |e: std::io::Error| Error::Write(format!("netcdf: {e}"));
    let mut write_at = |offset: u64, bytes: &[u8]| {
        writer
            .seek(SeekFrom::Start(offset))
            .and_then(|_| writer.write_all(bytes))
            .map_err(failed)
    };
    write_at(
        0,
        &Header::encode(format, &dimensions, &attributes, &variables),
    )?;
    for variable in &variables {
        let padding = (variable.stored_bytes() - variable.byte_count) as usize;
        write_at(variable.begin + variable.byte_count, &vec![0; padding])?;
    }
    let [grid_mapping, y, x, band_variables @ ..] = variables.as_slice() else {
        unreachable!("the grid mapping, y and x are always in the list")
    };
    write_at(grid_mapping.begin, &[0])?;
    for (variable, axis) in [(y, &cf_grid.y), (x, &cf_grid.x)] {
        let coordinates = bytes_of(&axis.coordinates, f64::to_be_bytes);
        write_at(variable.begin, &coordinates)?;
    }
    cells
        .for_each_strip(|first_row, strip| {
            for (band, band_cells) in strip.bands.bands().iter().enumerate() {
                let bytes = big_endian_bytes(band_cells);
                refuse_default_fill(band, bands[band], &bytes, format)?;
                let row_bytes = bytes.len() / strip.height();
                write_at(
                    band_variables[band].begin + (first_row * row_bytes) as u64,
                    &bytes,
                )?;
            }
            Ok(())
        })
        .await?;
    writer.flush().map_err(failed)
}
