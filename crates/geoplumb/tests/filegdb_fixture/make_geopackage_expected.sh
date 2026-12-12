#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")"
# gdal writes the area and scope of its proj.db into a compound crs row, which match geoplumb's only on the EPSG v13.102 data projicio holds
: "${PROJ_DATA:?set PROJ_DATA to the share/proj directory of PROJ 9.9.0, which holds EPSG v13.102}"
fixtures=(fixture curves items multipatch compound)
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT

for name in "${fixtures[@]}"; do
    ogr2ogr -f GPKG "$scratch/$name.gpkg" "$name.gdb" 2>/dev/null
done

python3 -I - "$scratch" "${fixtures[@]}" <<'PY'
import json
import sqlite3
import sys

scratch = sys.argv[1]
fixtures = sys.argv[2:]


def dump_table(connection, table):
    contents = connection.execute(
        "SELECT data_type, identifier, min_x, min_y, max_x, max_y, srs_id FROM gpkg_contents "
        "WHERE table_name = ?", (table,)).fetchone()
    geometry_column = connection.execute(
        "SELECT column_name, geometry_type_name, srs_id, z, m FROM gpkg_geometry_columns "
        "WHERE table_name = ?", (table,)).fetchone()
    srs = connection.execute(
        "SELECT * FROM gpkg_spatial_ref_sys WHERE srs_id = ?", (contents[6],)).fetchone()
    extensions = connection.execute(
        "SELECT column_name, extension_name, definition, scope FROM gpkg_extensions "
        "WHERE table_name = ? AND (extension_name LIKE 'gpkg_geom_%' "
        "OR extension_name = 'gpkg_rtree_index') ORDER BY extension_name", (table,)).fetchall()
    metadata = connection.execute(
        "SELECT md.id, md.md_scope, md.md_standard_uri, md.mime_type, md.metadata, "
        "mdr.reference_scope, mdr.column_name, mdr.row_id_value, mdr.md_parent_id "
        "FROM gpkg_metadata md JOIN gpkg_metadata_reference mdr ON md.id = mdr.md_file_id "
        "WHERE mdr.table_name = ? ORDER BY md.id", (table,)).fetchall()
    rows = connection.execute(f'SELECT * FROM "{table}" ORDER BY 1').fetchall()
    return {
        "sql": connection.execute(
            "SELECT sql FROM sqlite_master WHERE name = ?", (table,)).fetchone()[0],
        "contents": list(contents),
        "geometry_column": None if geometry_column is None else list(geometry_column),
        "srs": None if srs is None else list(srs),
        "extensions": [list(extension) for extension in extensions],
        "metadata": [list(row) for row in metadata],
        "rows": [[value.hex() if isinstance(value, bytes) else value for value in row]
                 for row in rows],
    }


expected = {}
for name in fixtures:
    connection = sqlite3.connect(f"{scratch}/{name}.gpkg")
    tables = [row[0] for row in connection.execute(
        "SELECT table_name FROM gpkg_contents ORDER BY table_name")]
    expected[name] = {table: dump_table(connection, table) for table in tables}

with open("geopackage_expected.json", "w") as out:
    json.dump(expected, out, indent=1, sort_keys=True)
    out.write("\n")
PY
