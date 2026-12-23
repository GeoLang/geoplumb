use std::collections::BTreeSet;
use std::path::PathBuf;

use projicio_core::horizontal_shift_grid::{accepted_names, is_available, proj_directories};
use projicio_core::iso19111::Crs;
use projicio_core::operation_factory::{
    CrsToCrsOptions, GridAvailabilityUse, crs_to_crs_operations,
};

use super::file_stamp;

fn grid_version(name: &str, directories: &[PathBuf]) -> String {
    if !is_available(name) {
        return "absent".to_string();
    }
    let names = accepted_names(name);
    let file = directories
        .iter()
        .flat_map(|directory| names.iter().map(|name| directory.join(name)))
        .find(|path| path.is_file());
    match file {
        Some(path) => file_stamp(&path),
        None => "registered without a file".to_string(),
    }
}

pub(crate) fn proj_grid_versions(
    from: &str,
    to: &str,
) -> Result<BTreeSet<String>, projicio_core::Error> {
    // projicio_core::Transform::new runs the same search, so these are the grids it can shift with
    let operations = crs_to_crs_operations(
        &Crs::from_user_input(from)?,
        &Crs::from_user_input(to)?,
        None,
        None,
        CrsToCrsOptions::default(),
        GridAvailabilityUse::DiscardOperationIfMissingGrid,
    )?;
    let directories = proj_directories();
    Ok(operations
        .iter()
        .flat_map(|operation| operation.operation().grids_needed())
        // PROJ's +nadgrids lists file names with commas, and a leading @ marks one that can be missing
        .flat_map(|grid| grid.file_name.split(','))
        .map(|name| name.trim_start_matches('@'))
        .map(|name| format!("{name} {}", grid_version(name, &directories)))
        .collect())
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use projicio_core::horizontal_shift_grid::register_from_directory;

    use super::*;

    #[test]
    fn a_grid_file_replaced_in_place_has_another_version() {
        let fixtures = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/rpc_fixture");
        let grid = "us_nga_egm08_25.tif";
        register_from_directory(&fixtures, grid).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let directories = [directory.path().to_path_buf()];
        assert_eq!(
            grid_version(grid, &directories),
            "registered without a file"
        );
        let path = directory.path().join(grid);
        std::fs::copy(fixtures.join(grid), &path).unwrap();
        let first = grid_version(grid, &directories);
        assert_eq!(grid_version(grid, &directories), first);
        let file = std::fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(SystemTime::now() - Duration::from_secs(3600))
            .unwrap();
        assert_ne!(grid_version(grid, &directories), first);
        assert_eq!(grid_version("geoplumb_absent.gsb", &directories), "absent");
    }
}
