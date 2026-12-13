: "${GEOPLUMB_PROOF_DATA:?set GEOPLUMB_PROOF_DATA to the directory proofs/fetch.sh downloads into}"
dem=$GEOPLUMB_PROOF_DATA/Copernicus_DSM_COG_10_N46_00_E007_00_DEM.tif
worldcover=$GEOPLUMB_PROOF_DATA/ESA_WorldCover_10m_2021_v200_N45E006_Map.tif
countries=$GEOPLUMB_PROOF_DATA/ne_110m_admin_0_countries.geojson
provinces=$GEOPLUMB_PROOF_DATA/ne_10m_admin_1_states_provinces.geojson
oisst_days=("$GEOPLUMB_PROOF_DATA"/oisst-avhrr-v02r01.2024010{1,2,3}.nc)
era5=$GEOPLUMB_PROOF_DATA/era5_t2m.nc
liechtenstein=$GEOPLUMB_PROOF_DATA/liechtenstein-261209.osm.pbf
# grib2 fields of the 2026-12-10 00z runs: hrrr conus and alaska, gfs 0.25 degree and its gaussian surface flux grid,
# ecmwf ifs open data and one mrms reflectivity composite
grib_files=("$GEOPLUMB_PROOF_DATA"/grib-{hrrr,hrrr-alaska,gfs,gfs-gaussian,ecmwf,mrms}-20261210.grib2)
gdal_gml_samples=(archsites bom choicepolygonmultipolygon datetime expected_gml_gml32 expected_gml_gml3 expected_gml_gml3degree feature_with_gml_description first_feature_without_geometry global_geometry gmlattributes gnis_pop_100 gnis_pop_110 multiple_geometry_fields_srs_detection same_nested_property_name testfmegml testlistfields ticket_2349_test_1 utf8 wfs10 wfs11 wfs20 wfs_200_multiplelayers)
gpx_files=("$GEOPLUMB_PROOF_DATA"/fells_loop.gpx "$GEOPLUMB_PROOF_DATA"/osm-trace-8800000.gpx "$GEOPLUMB_PROOF_DATA"/gdal-test.gpx)
gml_files=("${gdal_gml_samples[@]/#/$GEOPLUMB_PROOF_DATA/gdal-}")
gml_files=("${gml_files[@]/%/.gml}")
# wfs GetFeature responses saved on 2026-12-10, as <file>|<sha256>|<url they were saved from>. servers answer with a
# new timestamp each time, so a fresh download does not match and fetch.sh refuses it
wfs_responses=(
  "$GEOPLUMB_PROOF_DATA/wfs-mapserver-wfs10.gml|91977a3d40d743a3b871ba3565759dfb10d927d691188359821a017d563ccd41|https://demo.mapserver.org/cgi-bin/wfs?SERVICE=WFS&VERSION=1.0.0&REQUEST=GetFeature&TYPENAME=cities&MAXFEATURES=40"
  "$GEOPLUMB_PROOF_DATA/wfs-mapserver-wfs11.gml|34ba6ad4cac03e9bae24b0165259a5e7d9bed0db2492307822d82bd1c7329462|https://demo.mapserver.org/cgi-bin/wfs?SERVICE=WFS&VERSION=1.1.0&REQUEST=GetFeature&TYPENAME=continents&MAXFEATURES=5"
  "$GEOPLUMB_PROOF_DATA/wfs-mapserver-wfs20.gml|d43f5bad425e97ce81f64af26b252f510a8b76bfede01e0ed408837f26425861|https://demo.mapserver.org/cgi-bin/wfs?SERVICE=WFS&VERSION=2.0.0&REQUEST=GetFeature&TYPENAMES=continents&COUNT=8"
  "$GEOPLUMB_PROOF_DATA/wfs-geoserver-dwd-wfs11.gml|5c232f14e52b088f00935b842b6e504caa736e3f471112bbea653068a1864a7c|https://maps.dwd.de/geoserver/dwd/wfs?service=WFS&version=1.1.0&request=GetFeature&typeName=dwd:Warngebiete_Kreise&maxFeatures=40"
  "$GEOPLUMB_PROOF_DATA/wfs-geoserver-dwd-wfs20.gml|0dd8b87b2abcbbdc033d8efc7750da23e44f6fc01724abb310471c7f69ef9cbd|https://maps.dwd.de/geoserver/dwd/wfs?service=WFS&version=2.0.0&request=GetFeature&typeNames=dwd:Warngebiete_Kreise&count=40"
  "$GEOPLUMB_PROOF_DATA/wfs-pdok-wfs20.gml|d9dbc10317b9ff1375bccc97eb5434482b98e35c63c7a1b89e46ea0ab425d374|https://service.pdok.nl/cbs/gebiedsindelingen/2023/wfs/v1_0?service=WFS&version=2.0.0&request=GetFeature&typeName=gebiedsindelingen:provincie_gegeneraliseerd&count=12"
  "$GEOPLUMB_PROOF_DATA/wfs-nrw-wfs20.gml|e0c74a8ee5768f2544c4fb97064685b6df21680b731459ef427812f4985db425|https://www.wfs.nrw.de/geobasis/wfs_nw_dvg?SERVICE=WFS&VERSION=2.0.0&REQUEST=GetFeature&TYPENAMES=dvg:nw_dvg1_rbz&COUNT=5"
)
gml_files+=("${wfs_responses[@]%%|*}")
# arcgis server query responses, us states and the first 1000 massachusetts census block groups the server sends
esrijson_responses=(
  "$GEOPLUMB_PROOF_DATA/esrijson-usa-states.json|84c0e8e37e64090d220e09211079b6956e6d169383bf7fa23ae2a1ea614b33df|https://sampleserver6.arcgisonline.com/arcgis/rest/services/USA/MapServer/2/query?where=1%3D1&outFields=*&f=json"
  "$GEOPLUMB_PROOF_DATA/esrijson-ma-block-groups.json|f1904d6df5566e30784b5525057107e0c84cae629e131235f0c68fc592efecef|https://sampleserver6.arcgisonline.com/arcgis/rest/services/Census/MapServer/1/query?where=STATE_FIPS%3D%2725%27&outFields=*&f=json"
)

require_inputs() {
  local input
  for input in "$@"; do
    [ -s "$input" ] || { echo "INCONCLUSIVE: $input is missing, run proofs/fetch.sh"; exit 1; }
  done
}

file_grid() {
  # prints west south east north pixel epsg, the grid `geoplumb run` takes to write a raster onto its own pixels
  python3 -I -c '
import sys
from osgeo import gdal, osr
gdal.UseExceptions()
osr.UseExceptions()
dataset = gdal.Open(sys.argv[1])
origin_x, pixel_x, _, origin_y, _, pixel_y = dataset.GetGeoTransform()
if pixel_x != -pixel_y:
    sys.exit(f"{sys.argv[1]} has {pixel_x} by {-pixel_y} pixels, and run takes one square pixel size")
reference = osr.SpatialReference(wkt=dataset.GetProjection())
reference.AutoIdentifyEPSG()
print(*map(repr, [origin_x, origin_y + dataset.RasterYSize * pixel_y, origin_x + dataset.RasterXSize * pixel_x, origin_y, pixel_x]), reference.GetAuthorityCode(None))
' "$1"
}
