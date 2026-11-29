#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

columns=33
rows=45
grid() {
  printf 'ncols %d\nnrows %d\nxllcorner 7.0\nyllcorner %s\ncellsize 0.001\n' \
    "$columns" "$rows" "$(echo "47.0 - $rows * 0.001" | bc -l)"
  awk -v columns="$columns" -v rows="$rows" -v by="$1" 'BEGIN {
    for (row = 0; row < rows; row++) {
      line = ""
      for (column = 0; column < columns; column++)
        line = line (column ? " " : "") (by == "column" ? column : row)
      print line
    }
  }'
}
grid column > "$work/column.asc"
grid row > "$work/row.asc"
gdalbuildvrt -q -separate "$work/bands.vrt" "$work/column.asc" "$work/row.asc"
gdal_translate -q -ot Byte -a_srs EPSG:4326 \
  -co TILED=YES -co BLOCKXSIZE=16 -co BLOCKYSIZE=16 -co COMPRESS=DEFLATE \
  "$work/bands.vrt" odd_overviews.tif
gdaladdo -q -r nearest odd_overviews.tif 2 4 8
