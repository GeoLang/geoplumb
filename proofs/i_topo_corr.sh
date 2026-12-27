# usage: grass --tmp-project EPSG:32632 --exec bash proofs/i_topo_corr.sh <work directory> <west> <south> <east> <north> <resolution> < cases
# a case is a line of name, sun zenith and azimuth from grid north. reads dem.tif, <name>.tif and ours-<name>.tif, writes the
# illumination angle-<name>.tif, shadow-<name>.tif from r.horizon and the four methods of i.topo.corr over the cells geoplumb
# fits: those it gives a value, less the level ground whose cosine is within 0.02 of the zenith's
set -e
work=$1 west=$2 south=$3 east=$4 north=$5 resolution=$6
r.in.gdal --quiet input="$work/dem.tif" output=dem
while read -r case zenith azimuth; do
  g.region raster=dem
  i.topo.corr --quiet -i base=dem zenith="$zenith" azimuth="$azimuth" output=coarse_angle --overwrite
  direction=$(awk "BEGIN { print (450 - $azimuth) % 360 }")
  r.horizon --quiet --overwrite -d elevation=dem direction="$direction" maxdistance=12000 output=horizon
  r.mapcalc --quiet --overwrite expression="shadow = if($(g.list type=raster pattern='horizon_*') > 90 - $zenith, 1, 0)"
  g.remove --quiet -f type=raster pattern='horizon_*'
  g.region w="$west" s="$south" e="$east" n="$north" res="$resolution"
  r.out.gdal --quiet -c -f input=shadow output="$work/shadow-$case.tif" format=GTiff type=Byte nodata=255
  r.resamp.interp --quiet input=coarse_angle output=every_angle method=bilinear --overwrite
  r.in.gdal --quiet --overwrite input="$work/ours-$case.tif" output=ours
  level=$(awk "BEGIN { print cos($zenith * atan2(0, -1) / 180) }")
  r.mapcalc --quiet --overwrite \
    expression="angle = if(every_angle > 0 && abs(every_angle - $level) > 0.02 && !isnull(ours.1), every_angle, null())"
  r.out.gdal --quiet -c input=every_angle output="$work/every-angle-$case.tif" format=GTiff type=Float64 nodata=-9999
  r.out.gdal --quiet -c input=angle output="$work/angle-$case.tif" format=GTiff type=Float64 nodata=-9999
  g.remove --quiet -f type=raster pattern='image.*'
  r.in.gdal --quiet --overwrite input="$work/$case.tif" output=image
  count=$(g.list type=raster pattern='image.*' | wc -l)
  bands=
  for band in $(seq "$count"); do
    r.mapcalc --quiet --overwrite expression="band$band = double(image.$band)"
    bands=$bands,band$band
  done
  for method in c-factor minnaert percent cosine; do
    i.topo.corr --overwrite base=angle input="${bands#,}" output=corrected zenith="$zenith" method="$method" 2>"$work/$method-$case.log"
    for band in $(seq "$count"); do
      r.out.gdal --quiet -c input="corrected.band$band" output="$work/$method-$case-$band.tif" format=GTiff type=Float64 nodata=-9999
    done
  done
done
