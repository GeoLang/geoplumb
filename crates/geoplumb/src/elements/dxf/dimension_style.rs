use super::groups::{Entity, Group};

#[derive(Debug, Clone)]
pub(super) struct DimensionStyle {
    pub scale: f64,
    pub arrow_size: f64,
    pub extension_offset: f64,
    pub extension_overshoot: f64,
    pub hides_first_extension: bool,
    pub hides_second_extension: bool,
    pub text_above_line: bool,
    pub text_gap: f64,
    pub decimals: usize,
    pub leader_arrow_handle: Vec<u8>,
}

impl Default for DimensionStyle {
    fn default() -> Self {
        // autocad's defaults, as gdal's ACGetDimStylePropertyDefault gives them
        DimensionStyle {
            scale: 1.0,
            arrow_size: 0.18,
            extension_offset: 0.0625,
            extension_overshoot: 0.18,
            hides_first_extension: false,
            hides_second_extension: false,
            text_above_line: false,
            text_gap: 0.09,
            decimals: 4,
            leader_arrow_handle: Vec::new(),
        }
    }
}

impl DimensionStyle {
    pub(super) fn from_record(record: &Entity) -> Result<DimensionStyle, String> {
        let mut style = DimensionStyle::default();
        for group in &record.groups {
            style.set(group.code.into(), group)?;
        }
        Ok(style)
    }

    fn set(&mut self, variable: i64, value: &Group) -> Result<(), String> {
        match variable {
            40 => self.scale = value.real()?,
            41 => self.arrow_size = value.real()?,
            42 => self.extension_offset = value.real()?,
            44 => self.extension_overshoot = value.real()?,
            75 => self.hides_first_extension = value.integer()? != 0,
            76 => self.hides_second_extension = value.integer()? != 0,
            77 => self.text_above_line = value.integer()? > 0,
            147 => self.text_gap = value.real()?,
            271 => self.decimals = value.count()?.min(20),
            341 => self.leader_arrow_handle = value.value.to_vec(),
            _ => {}
        }
        Ok(())
    }

    pub(super) fn apply_overrides(&mut self, entity: &Entity) -> Result<(), String> {
        // the extended data of an entity lists each overridden variable as its DIMSTYLE group code in a 1070 and its value
        let mut in_autocad_data = false;
        let mut groups = entity.groups.iter();
        while let Some(group) = groups.next() {
            match group.code {
                1001 => in_autocad_data = group.keyword() == "ACAD",
                1070 if in_autocad_data => {
                    let variable = group.integer()?;
                    if let Some(value) = groups.next() {
                        self.set(variable, value)?;
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }
}
