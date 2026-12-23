pub(crate) fn split_at_antimeridian(points: Vec<(f64, f64)>) -> Vec<Vec<(f64, f64)>> {
    let mut longitudes: Vec<f64> = points.iter().map(|&(longitude, _)| longitude).collect();
    longitudes.sort_by(f64::total_cmp);
    // longitudes more than 180 degrees apart are closer to each other across 180 than across 0
    let Some(last_before_gap) = longitudes
        .windows(2)
        .find(|pair| pair[1] - pair[0] > 180.0)
        .map(|pair| pair[0])
    else {
        return vec![points];
    };
    let latitudes = || points.iter().map(|&(_, latitude)| latitude);
    let south = latitudes().fold(f64::INFINITY, f64::min);
    let north = latitudes().fold(f64::NEG_INFINITY, f64::max);
    let (mut east_of_180, mut west_of_180): (Vec<_>, Vec<_>) = points
        .iter()
        .partition(|&&(longitude, _)| longitude <= last_before_gap);
    west_of_180.extend([(180.0, south), (180.0, north)]);
    east_of_180.extend([(-180.0, south), (-180.0, north)]);
    vec![west_of_180, east_of_180]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_points_on_both_sides_of_180_are_split() {
        let world: Vec<(f64, f64)> = (-18..=18)
            .map(|step| (f64::from(step) * 10.0, 5.0))
            .collect();
        for points in [vec![(-1.0, 0.0), (178.0, 1.0)], world] {
            assert_eq!(split_at_antimeridian(points.clone()), [points]);
        }
        assert_eq!(
            split_at_antimeridian(vec![(-179.0, 3.0), (179.0, 1.0), (-178.0, 2.0)]),
            [
                vec![(179.0, 1.0), (180.0, 1.0), (180.0, 3.0)],
                vec![(-179.0, 3.0), (-178.0, 2.0), (-180.0, 1.0), (-180.0, 3.0)],
            ]
        );
    }
}
