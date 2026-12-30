use geoplumb::Transform;
use geoplumb::elements::plant_water_use::{PlantWaterUse, WeatherBands};
use geoplumb::elements::{Connectedness, Sieve};

#[test]
fn another_day_or_smallest_area_is_not_taken_from_the_cache() {
    let of_day = |date| {
        let water_use = PlantWaterUse::new(WeatherBands::Every, date).unwrap();
        water_use.identity()
    };
    assert_ne!(of_day("2026-07-06"), of_day("2026-07-07"));
    let of_area = |area| Sieve::with_smallest_area(area, Connectedness::Four, None).identity();
    assert_ne!(of_area(1000.0), of_area(2000.0));
}
