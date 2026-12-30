use projicio_core::Coord3d;
use serde::Deserialize;
use terrano_core::{
    DayAndLatitude, DayOfWeather, hargreaves_evapotranspiration, vapour_pressure_of_mean_humidity,
};

use crate::caps::{Caps, Constraint, Crs};
use crate::chunk::Chunk;
use crate::element::{InputArea, Transform};
use crate::elements::stac::{civil_from_days, days_from_civil, days_since_1970};
use crate::elements::tasseled_cap::{from_every_pixel, measurements_from_bands};
use crate::error::{Error, Result};
use crate::window::WindowReq;

// highest and lowest temperature of the day in °C
const TEMPERATURE_BANDS: usize = 2;
// and mean relative humidity in %, wind at 2 m in m/s, solar radiation of the day in MJ/m2 and height above the sea in m
const WEATHER_BANDS: usize = 6;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WeatherBands {
    // hargreaves
    Temperatures,
    // penman and monteith
    Every,
}

#[derive(Debug)]
pub struct PlantWaterUse {
    weather: WeatherBands,
    day_of_year: u16,
    to_lonlat: Option<projicio_core::Transform>,
}

fn day_of_year(date: &str) -> Result<u16> {
    let day = days_since_1970(date)?;
    let (year, _, _) = civil_from_days(day);
    Ok((day - days_from_civil(year, 1, 1)) as u16 + 1)
}

fn check_temperatures(highest: f64, lowest: f64) -> Result<()> {
    // the hottest air on record has 56.7 °C
    const HOTTEST_CELSIUS: f64 = 60.0;
    if highest > HOTTEST_CELSIUS {
        return Err(Error::Weather(format!(
            "a temperature is {highest}, and they have to be in °C: take 273.15 off kelvin, and for °F take 32 off and divide by 1.8"
        )));
    }
    if highest < lowest {
        return Err(Error::Weather(format!(
            "the highest temperature of a day is {highest} and the lowest {lowest}: the first band is the highest, the second the lowest"
        )));
    }
    Ok(())
}

fn check_weather(
    [_, _, humidity, wind, solar, elevation]: [f64; WEATHER_BANDS],
    above_the_air: f64,
) -> Result<()> {
    // deserts have a few percent, and shares from 0 to 1 are 1 at most
    const DRIEST_PERCENT: f64 = 1.0;
    // resampled cells of 100 % can come out a hair above it
    const DAMPEST_PERCENT: f64 = 100.5;
    if humidity <= DRIEST_PERCENT || humidity > DAMPEST_PERCENT {
        return Err(Error::Weather(format!(
            "band 3 is the mean relative humidity in %, and a cell has {humidity}: multiply a share from 0 to 1 by 100"
        )));
    }
    if wind < 0.0 {
        return Err(Error::Weather(format!(
            "band 4 is the wind speed in m/s, and a cell has {wind}"
        )));
    }
    // land goes from the dead sea at -430 m to mount everest at 8849 m
    if !(-500.0..=9000.0).contains(&elevation) {
        return Err(Error::Weather(format!(
            "band 6 is the height above the sea in m, and a cell has {elevation}. If that stands for no value, set it as the nodata value of the raster"
        )));
    }
    // twilight adds a little where the sun hardly rises
    const TWILIGHT_MEGAJOULES: f64 = 1.0;
    if !(0.0..=above_the_air + TWILIGHT_MEGAJOULES).contains(&solar) {
        return Err(Error::Weather(format!(
            "band 5 is the solar radiation of the day in MJ/m², and a cell has {solar} where {above_the_air:.1} arrive above the air: multiply a mean in W/m² by 0.0864"
        )));
    }
    Ok(())
}

impl PlantWaterUse {
    pub fn new(weather: WeatherBands, date: &str) -> Result<PlantWaterUse> {
        Ok(PlantWaterUse {
            weather,
            day_of_year: day_of_year(date)?,
            to_lonlat: None,
        })
    }

    fn water_of_temperatures(
        &self,
        place: DayAndLatitude,
        [highest, lowest]: [f64; TEMPERATURE_BANDS],
    ) -> Result<f64> {
        check_temperatures(highest, lowest)?;
        Ok(hargreaves_evapotranspiration(highest, lowest, place))
    }

    fn water_of_weather(&self, place: DayAndLatitude, bands: [f64; WEATHER_BANDS]) -> Result<f64> {
        let [highest, lowest, humidity, wind, solar, elevation] = bands;
        check_temperatures(highest, lowest)?;
        check_weather(bands, place.extraterrestrial_radiation())?;
        let day = DayOfWeather {
            highest_celsius: highest,
            lowest_celsius: lowest,
            vapour_pressure_kilopascals: vapour_pressure_of_mean_humidity(
                highest, lowest, humidity,
            ),
            wind_metres_per_second: wind,
            solar_megajoules_per_square_metre: solar,
        };
        Ok(day.reference_evapotranspiration(place, elevation))
    }
}

impl Transform for PlantWaterUse {
    fn identity(&self) -> String {
        format!("PlantWaterUse {:?} day={}", self.weather, self.day_of_year)
    }

    fn constraint(&self) -> Constraint {
        let bands = match self.weather {
            WeatherBands::Temperatures => TEMPERATURE_BANDS,
            WeatherBands::Every => WEATHER_BANDS,
        };
        measurements_from_bands(bands, 1)
    }

    fn configure(&mut self, input: &Caps, _area: InputArea, _output: &Caps) -> Result<()> {
        let crs = input.crs();
        let to_lonlat =
            projicio_core::Transform::new(&crs.transform_input(), &Crs::wgs84().transform_input());
        self.to_lonlat = Some(to_lonlat.map_err(|e| Error::Crs(format!("{crs}: {e}")))?);
        Ok(())
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(*out)
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let input = input.raster()?.crop_to(&out.bbox);
        let columns = input.width();
        let to_lonlat = self.to_lonlat.as_ref().expect("configure runs first");
        let place_of = |pixel: usize| -> Result<DayAndLatitude> {
            let x = input.bbox.min_x + ((pixel % columns) as f64 + 0.5) * input.resolution;
            let y = input.bbox.max_y - ((pixel / columns) as f64 + 0.5) * input.resolution;
            let place = to_lonlat.convert(Coord3d::new(x, y, 0.0)).map_err(|e| {
                Error::Crs(format!("the cell at {x}, {y} has no place on earth: {e}"))
            })?;
            Ok(DayAndLatitude {
                day_of_year: self.day_of_year,
                latitude_degrees: place.y,
            })
        };
        match self.weather {
            WeatherBands::Temperatures => from_every_pixel(&input, |pixel, bands| {
                Ok([self.water_of_temperatures(place_of(pixel)?, bands)?])
            }),
            WeatherBands::Every => from_every_pixel(&input, |pixel, bands| {
                Ok([self.water_of_weather(place_of(pixel)?, bands)?])
            }),
        }
    }
}
