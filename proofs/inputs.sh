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
# wfs GetFeature responses with their timeStamp attribute removed, as <file>|<sha256>|<url>
wfs_responses=(
  "$GEOPLUMB_PROOF_DATA/wfs-mapserver-wfs10.gml|91977a3d40d743a3b871ba3565759dfb10d927d691188359821a017d563ccd41|https://demo.mapserver.org/cgi-bin/wfs?SERVICE=WFS&VERSION=1.0.0&REQUEST=GetFeature&TYPENAME=cities&MAXFEATURES=40"
  "$GEOPLUMB_PROOF_DATA/wfs-mapserver-wfs11.gml|34ba6ad4cac03e9bae24b0165259a5e7d9bed0db2492307822d82bd1c7329462|https://demo.mapserver.org/cgi-bin/wfs?SERVICE=WFS&VERSION=1.1.0&REQUEST=GetFeature&TYPENAME=continents&MAXFEATURES=5"
  "$GEOPLUMB_PROOF_DATA/wfs-mapserver-wfs20.gml|98d53f93d4f53fcc68dd46f793d5b900db31cdb74d24dcc757a8c86beeff8494|https://demo.mapserver.org/cgi-bin/wfs?SERVICE=WFS&VERSION=2.0.0&REQUEST=GetFeature&TYPENAMES=continents&COUNT=8"
  "$GEOPLUMB_PROOF_DATA/wfs-geoserver-dwd-wfs11.gml|6df21e77ff9f3ad6dda9c2098e7d09020e782beb680dbd97a46bf166ad74cbda|https://maps.dwd.de/geoserver/dwd/wfs?service=WFS&version=1.1.0&request=GetFeature&typeName=dwd:Pollenfluggebiete&maxFeatures=40"
  "$GEOPLUMB_PROOF_DATA/wfs-geoserver-dwd-wfs20.gml|1003d80badf9209cc49796dbafc2a055ff052ad3177c2af7af612eb3a9e2bb02|https://maps.dwd.de/geoserver/dwd/wfs?service=WFS&version=2.0.0&request=GetFeature&typeNames=dwd:Pollenfluggebiete&count=40"
  "$GEOPLUMB_PROOF_DATA/wfs-pdok-wfs20.gml|44d4c1dd8f902bedc90da8ebe241aad8f17886826786c2b620fac3ed0334bec5|https://service.pdok.nl/cbs/gebiedsindelingen/2023/wfs/v1_0?service=WFS&version=2.0.0&request=GetFeature&typeName=gebiedsindelingen:provincie_gegeneraliseerd&count=12"
  "$GEOPLUMB_PROOF_DATA/wfs-nrw-wfs20.gml|42d80f9bf89b974db44f84613a48a1c2d00cec8078758c0149ac14af3c7cb5c0|https://www.wfs.nrw.de/geobasis/wfs_nw_dvg?SERVICE=WFS&VERSION=2.0.0&REQUEST=GetFeature&TYPENAMES=dvg:nw_dvg1_rbz&COUNT=5"
)
gml_files+=("${wfs_responses[@]%%|*}")
# arcgis server query responses, us states and the first 1000 massachusetts census block groups the server sends
esrijson_responses=(
  "$GEOPLUMB_PROOF_DATA/esrijson-usa-states.json|84c0e8e37e64090d220e09211079b6956e6d169383bf7fa23ae2a1ea614b33df|https://sampleserver6.arcgisonline.com/arcgis/rest/services/USA/MapServer/2/query?where=1%3D1&outFields=*&f=json"
  "$GEOPLUMB_PROOF_DATA/esrijson-ma-block-groups.json|f1904d6df5566e30784b5525057107e0c84cae629e131235f0c68fc592efecef|https://sampleserver6.arcgisonline.com/arcgis/rest/services/Census/MapServer/1/query?where=STATE_FIPS%3D%2725%27&outFields=*&f=json"
)
# gdal's mapinfo driver tests at gdal 3.13.3, each file with its sha256, into one directory since a .tab names its
# .dat, .map and .id by its own base name
mapinfo_data=$GEOPLUMB_PROOF_DATA/mapinfo
mapinfo_files=(
  "all_geoms.dat|81bc78c2721694653ca09d6ecafde69aef459492521a18bf519ca4a1fac4f066"
  "all_geoms.id|2efe691185be74769ba618a01a890a5a9f89e01425ac5e0f7191666edb1f5b20"
  "all_geoms.map|67724ed437d29c496cfa50c642f86541f1dd5fcbd171d1407683cfed435d44f2"
  "all_geoms.tab|f0b030fc4a9a80acd45d8a2981626a0d89233334bed020ce54e6a6a5615ea264"
  "all_possible_fields.dat|bc37d22756ecbb30e8dc50c0feb89f1031bda76e3bce6261f2db0cfb105ab083"
  "all_possible_fields.tab|503cebac5213e52d3fe12a96524562cee343dcecd1f67617c37f88e07e82ec6a"
  "aspatial.dat|d15b380b393d3c1cffc4ce00bddc5f0068aee7e000ec25f1e9f4bd091585f4eb"
  "aspatial.id|15ec7bf0b50732b49f8228e07d24365338f9e3ab994b00af08e5a3bffe55fd8b"
  "aspatial.map|c891e18020e15f4f82d59a550264b52816ddc654e18fe386a0740d6428cef73f"
  "aspatial.tab|74923eaa8d29e49ed98c5b6d4d72b9cf6b2d08e162676ffaddceffd33a907dc9"
  "lambert93_francais.DAT|1b8abf49fbbd5cf4a0315174124ce0d32ed7d84cefe81a8c6515e903bf67e0dc"
  "lambert93_francais.ID|e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
  "lambert93_francais.MAP|d836e6216364d4486331338719091c5cb8aacf3ac8ceb00df2ed50ea7afb5557"
  "lambert93_francais.TAB|a59a365f69f6f6adce1dc8f3c7e051332bc1987299758357a6af4a04f42cc1f5"
  "polygon_without_index.dat|a015f31affea0b489e0500f05a9b755237dcd10c58d6e36c5552afb7081217d9"
  "polygon_without_index.id|e02ecdfdbed455b2b402bc6292b640c985ef0ce061a2e692c25765c0664024ad"
  "polygon_without_index.map|4f85204e74bfe47279dc2298973a622c0111f395bf5931829547d76774f9b1a3"
  "polygon_without_index.tab|23657dfe1b50b6a0048aef7d7d9ed0cdeed4bd3e96033f0f9ca576c9faf82320"
  "poly_indexed.dat|83c96b60cbde8112339135e1b68e950da97e490776e7754cec3285f766346825"
  "poly_indexed.id|f005e490d45ef6a60974e5c2dd3575c3ea06af324ab2bc3f1c3f10f03802b64d"
  "poly_indexed.map|1ae3d72e2d9125a05fde2430dcb7000d15d7849c49f6054e6c612128bdc0972d"
  "poly_indexed.tab|31ca0fb4efc954778a784d9fc41a242745889852ef464537b20da6fc3038fb74"
  "single_point_mapinfo.dat|26115b6f895e41928c82c98f61f3340b236d79bd5d5ca09bc5af0b8142d4c9ab"
  "single_point_mapinfo.id|79b8326811c8aed22ebded58c3707f8c4a8bb778d565a89777a2739f2573644d"
  "single_point_mapinfo.map|5c6eb763f822e0fc0c66567138459f07aaf5229725428468479e765c8bee6632"
  "single_point_mapinfo.tab|0cc8cbac8ecc2f7b9cb2c753a31e665da50c0413c8ab556a31324f57a9da56c0"
  "tab-win1251.DAT|12f39ee65c7284baa61a2fc33bdb18e6a4f3a82292f497afcbb521f0ecf5369a"
  "tab-win1251.ID|7df677236a50a271049ae2603cd558091bc1cc9d00f2e0bfc840d0168d05e724"
  "tab-win1251.MAP|4a36b664bea0f9a14c1c034a416e9f0be2ec661835ec35a949d01219a9ba442d"
  "tab-win1251.TAB|a74e3af53342229d4df90d01904bba16063032f0ab16cd54077a34014464171f"
  "tab-win1251_text.dat|9c1d622be5d29739c6d9af972f353f4bf5419462bc24cfad1eca744866da9e3c"
  "tab-win1251_text.id|8ff1b73bc91c7755062e05c16cc5682aaffca12daa4367fd20ec3c4de0e976ca"
  "tab-win1251_text.map|19b23d371279ed35dcf1f60fb530f306d69a774228b32149f8626ebfb3f1e9a2"
  "tab-win1251_text.tab|be2c24b53ca069103d273983f7daadbca35c4af272d6ec7d81f41636f96239ec"
  "utm31.DAT|dd778421107d3d4e97bbca38676bde1ada278887bccb30deefc771cb2d86a9cb"
  "utm31.ID|34731d15c9cfe10261ef1005ccc6ff70e5e83fe9250874704bb5350d78ea54c0"
  "utm31.MAP|5435aa507e511d894b66de90d5f45627ea11aae3df09d67bb556af3d96629943"
  "utm31.TAB|548d2f7f1835cfcb9ec29e8bc3279d2102ccaf752eb9b4c3911b74c321a135e8"
  "first_table.dat|ccffbf709137d558c9f2fbe0d8567af095559155a93e13af939c3219633074dd"
  "first_table.id|79b8326811c8aed22ebded58c3707f8c4a8bb778d565a89777a2739f2573644d"
  "first_table.map|4609d8fa31aabd5801a5933906b734f036ceab451d75262dd8acfed9cb69b641"
  "first_table.tab|29899bf33618ed9abe50db0e700cfe697ca7d58b2f6140896c41a4ecbb47f28e"
  "second_table.dat|7a89befb0114523eb1b143ffba1922eb88efd56cc42b8fc3fdc1fdf27aa437b3"
  "second_table.id|df3f619804a92fdb4057192dc43dd748ea778adc52bc498ce80524c014b81119"
  "second_table.map|c891e18020e15f4f82d59a550264b52816ddc654e18fe386a0740d6428cef73f"
  "second_table.tab|8183753d8f3585556fac2118310c6c800ccf28c5858fed2f256a57cf168e2382"
  "all_geoms.mif|1f04dc389b8b3fc7e19ab69d5ff91be50b33d1bc124aca88d22d1ea1e6a6cdc7"
  "all_possible_fields.mid|25ec3c398148007ffaa2bb45e7f05e9571623e3d876a12b62fa75aca85b2ce76"
  "all_possible_fields.mif|5500b00b55e31dc451d4f3e2b1a6301659706262fba97b1640701d0c2ba25db3"
  "multilinemid.mid|1bf44c52c0117cf19e13b2816b03e1613b570a843ae9ca1f6535fd7678a379ae"
  "multilinemid.mif|c3a95bd433d863b6062d40b17dac9108a549906f827d357c83b3308a0faaa5d1"
  "nomid.mif|bca23f1ef64165841c42ab0fb658efa44064efe9c7504c9298489f2895aa4382"
  "empty_first_field_with_tab_delimiter.mid|3386cb4cecde16b9c248b0223b3d42cdfc12c696dc6b5cee929c23fe1e69933c"
  "empty_first_field_with_tab_delimiter.mif|bf9dcec9ce6cd8c80b91aba195724b00375e1f2e5eabd28e18ee4dab444d0c83"
  "proj_34.mif|f0b262629b963c5e516697097608afe55c8df35cf0533f8e5c6caae46447f9e1"
  "proj_35.mif|6254db8768ea617545b5c523d211a9f612af2b0263d5c00704b64a27001ebe0b"
  "single_field.mid|5b79834f8803e18e71a2af7c9cc05bd37b2a5a2c7f167fc89a2a4688cc0c62f9"
  "single_field.mif|3793ee3ed1c2dda7b59c27cab07188eeeced903fe785840b3ee838a62887a19a"
  "small.mid|b8bcf0bdec91c5e978814f8aaa548445dac115bc77b07ee22c5b397ebc0c9d68"
  "small.mif|7c22ba60ae728a3f887264eeb6cfaaa4e4d127aaed9aac4a215d447bfc05ab88"
  "small_ntf.mid|b8bcf0bdec91c5e978814f8aaa548445dac115bc77b07ee22c5b397ebc0c9d68"
  "small_ntf.mif|f6119135d3cbe2df341702c8c339bfbea9351673f432465b227b5f757e5564f4"
  "utf8.mid|84e5e6540ddbcd705ded7ea84e0f1d75c31c917b01881b39b967f7042f43ef25"
  "utf8.mif|5b3a23c88073fbac0556901b185212fcf52d0a59d9f5d4089f0dc26f697ae014"
  "win1251.mid|13ee9284da60178b4c7bce0ebf20c07970b4076af01276c4b56fa8d269a5475d"
  "win1251.mif|5abc8b119714f1a8fc0139f33b36e8809c0849ad670e6d293268f228021d2650"
  "win1251_text.mid|75a11da44c802486bc6f65640aa48a730f0f684c5c07a42ba3cd1735eb3fb070"
  "win1251_text.mif|1ae2643f35f0bf3e223a30cba1b24a892af1dce6fd3391ac89000657b0793a9b"
  "all_geoms_block_32256.zip|546270e15cb4ae1fd35cd6048825ba89e8895128f65059e3260417ec09b4c865"
  "compr_symb_deleted_records.zip|6727d18c2418ebe7050067638155ab3d2c8a4d91978c3c1cd9db41714d80cada"
)
# gdal's rpc test files at gdal 3.13.3
gdal_rpc_byte=$GEOPLUMB_PROOF_DATA/gdal-byte_rpc.tif
gdal_rpc_text=$GEOPLUMB_PROOF_DATA/gdal-test_rpc.txt
gdal_rpc_unstable=$GEOPLUMB_PROOF_DATA/gdal-unstable_rpc_with_dem_source.tif
gdal_rpc_unstable_dem=$GEOPLUMB_PROOF_DATA/gdal-unstable_rpc_with_dem_elevation.tif
gdal_rpc_isd=$GEOPLUMB_PROOF_DATA/gdal-md_dg_2.tif
# gdal's dimap2 single_component product and til files, each in a directory of its own as the files name each other
gdal_dimap=$GEOPLUMB_PROOF_DATA/gdal-dimap2
gdal_dimap_files=(DIM_foo.XML IMG_foo_R1C1.TIF IMG_foo_R2C1.TIF RPC_foo.XML)
gdal_til=$GEOPLUMB_PROOF_DATA/gdal-til
gdal_til_files=(testtil.til testtil.imd byte.tif)
# esa's third party mission sensor product samples over la crau, © CNES and Airbus, each zip unzipped into a directory
esa_pneo=$GEOPLUMB_PROOF_DATA/esa-pneo4-subset
esa_spot6=$GEOPLUMB_PROOF_DATA/esa-spot6
esa_phr1b=$GEOPLUMB_PROOF_DATA/esa-phr1b
esa_dimaps=(
  "pneo_ms|$esa_pneo/WO_000194880_1_1_SAL24178541-1_ACQ_PNEO4_03432708887687/000194880_1_1_STD_A/IMG_01_PNEO4_MS-FS/DIM_PNEO4_202310081040542_MS-FS_SEN_PWOI_000194880_1_1_F_1.XML"
  "pneo_pan|$esa_pneo/WO_000194880_1_1_SAL24178541-1_ACQ_PNEO4_03432708887687/000194880_1_1_STD_A/IMG_01_PNEO4_PAN/DIM_PNEO4_202310081040542_PAN_SEN_PWOI_000194880_1_1_F_1.XML"
  "spot6_ms|$esa_spot6/LaCrauFrance_SO24012490-2-01_DS_SPOT6_202404211020526_FR1_FR1_FR1_FR1_E005N44_01263/PROD_SPOT6_001/VOL_SPOT6_001_A/IMG_SPOT6_MS_001_A/DIM_SPOT6_MS_202404211020526_SEN_6979210101.XML"
  "spot6_pan|$esa_spot6/LaCrauFrance_SO24012490-2-01_DS_SPOT6_202404211020526_FR1_FR1_FR1_FR1_E005N44_01263/PROD_SPOT6_001/VOL_SPOT6_001_A/IMG_SPOT6_P_001_A/DIM_SPOT6_P_202404211020526_SEN_6979210101.XML"
  "phr1b_ms|$esa_phr1b/Polygon1_SO24012539-2-01_DS_PHR1B_202404231033373_FR1_PX_E005N43_0118_03298/6979456101/IMG_PHR1B_MS_002/DIM_PHR1B_MS_202404231033373_SEN_6979456101-2.XML"
  "phr1b_pan|$esa_phr1b/Polygon1_SO24012539-2-01_DS_PHR1B_202404231033373_FR1_PX_E005N43_0118_03298/6979456101/IMG_PHR1B_P_001/DIM_PHR1B_P_202404231033373_SEN_6979456101-1.XML"
)
# copernicus glo-30 over the esa samples
crau_dems=("$GEOPLUMB_PROOF_DATA"/Copernicus_DSM_COG_10_N43_00_E00{4,5}_00_DEM.tif)
# esa worldcover over the esa samples
crau_worldcover=$GEOPLUMB_PROOF_DATA/ESA_WorldCover_10m_2021_v200_N42E003_Map.tif
# cuts of digital number products from otb's test data repository, each beside the metadata ossim read from the product
otb_data=$GEOPLUMB_PROOF_DATA/otb-data
otb_data_files=(
  "phr_xs.geom|4ce6354d37f16ef69c4f80a1f7b559e0e63579cfe1457dd2a9a1f3567a225e41"
  "phr_xs.tif|09fc6a71172cce766f1cbbe35c2972cecaa56d024eee715d95a084c62cda6997"
  "phr_pan.geom|985c55581df586128fceae26e84d300ab10e1be268e0890079e12bb69f415547"
  "phr_pan.tif|2958d935cccc3d5c83042c8f6134329bfc4fb102c47448b7eb05468dc4c9fb28"
  "WV2_MUL_ROI_1000_100.geom|4fdacd8929d412803bccf0c02371d90285bc12167281f0c9a76fb4356582297f"
  "WV2_MUL_ROI_1000_100.tif|b15b51a3eb0a7cda3bb51a73aca20a59f468b2f3986dc5aa3f55c41c19cf7984"
  "WV2_PAN_ROI_1000_100.geom|df51ca4ae4262ce76e85e3a53a0ae54b5d052855fe06d4b589fb9a51bd298771"
  "WV2_PAN_ROI_1000_100.tif|cc8cd9fcaa5f74c919add5b710d298dc3e9ad4a4cf3301417547fd60a546a58f"
  "QB_MUL_ROI_1000_100.geom|b8c5b790426f51dd17088ff3f29e689988837b9184b04244ecb64ad23e3f8500"
  "QB_MUL_ROI_1000_100.tif|ddbd9479d5996875f2b5ae555a483b3ac324d7ccd485e4952098279bd27fe8dc"
  "QB_PAN_ROI_1000_100.geom|b37d26a8f8f1f8314cc7eef8b16fae781872af80afc04b28622300295d802c03"
  "QB_PAN_ROI_1000_100.tif|ea78cd8ed7b78dea1853403caf6c6bc51e4ff7e80f76b11ed9a0297742b9ea8e"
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
