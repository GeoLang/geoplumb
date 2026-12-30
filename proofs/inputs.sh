: "${GEOPLUMB_PROOF_DATA:?set GEOPLUMB_PROOF_DATA to the directory proofs/fetch.sh downloads into}"
dem=$GEOPLUMB_PROOF_DATA/Copernicus_DSM_COG_10_N46_00_E007_00_DEM.tif
# glo-30 cells are 1 arcsecond of latitude by 2 of longitude between 60 and 70 degrees north
northern_dem=$GEOPLUMB_PROOF_DATA/Copernicus_DSM_COG_10_N60_00_E007_00_DEM.tif
# tiles of a sentinel-1 iw grdh product under lines 7800 to 11400 and pixels 16000 to 20300, the rest of each file empty
sentinel1_grd=$GEOPLUMB_PROOF_DATA/S1A_IW_GRDH_1SDV_20251025T172340_20251025T172405_061585_07B12B_A629.SAFE
# the metadata and band images of three products of tile T32TMT, which each cover a part of it
sentinel2_l1c=$GEOPLUMB_PROOF_DATA/S2B_MSIL1C_20261121T102239_N0513_R065_T32TMT_20261121T142942.SAFE
sentinel2_l1c_before_offsets=$GEOPLUMB_PROOF_DATA/S2A_MSIL1C_20220124T103331_N0301_R108_T32TMT_20220124T123744.SAFE
sentinel2_l2a=$GEOPLUMB_PROOF_DATA/S2B_MSIL2A_20261121T102239_N0513_R065_T32TMT_20261121T144600.SAFE
# half metre terrain models of a square kilometre from lidar, hills at 2624000 1204000 and a plain with canals at 2574000 1204000
lidar_terrains=("$GEOPLUMB_PROOF_DATA"/swissalti3d_2025_{2624,2574}-1204_0.5_2056_5728.tif)
worldcover=$GEOPLUMB_PROOF_DATA/ESA_WorldCover_10m_2021_v200_N45E006_Map.tif
valley_bottom_script=$GEOPLUMB_PROOF_DATA/r.valley.bottom.py
shading_cuts=("$GEOPLUMB_PROOF_DATA"/shading-{l1c,l2a,scl}-{20260927,20261027}.tif)
landsat_cuts=("$GEOPLUMB_PROOF_DATA"/shading-landsat-{20260913,20261015}.tif)
swir2_cuts=("$GEOPLUMB_PROOF_DATA"/shading-{l1c-20260927,landsat-20260913}-swir2.tif)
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
# gdal's dxf driver tests at gdal 3.13.3, each file with its sha256
dxf_data=$GEOPLUMB_PROOF_DATA/dxf
dxf_files=(
  "3d.dxf|bf6ee31550567592fdd203ef1e4f1a76f8a1d532328e9d9c248e4a9b692a1a2f"
  "3dface.dxf|0f340b83f05a236d5f21069f8fe6c52bb55e9ab803d67c4efe8a3905b050e16c"
  "BINARY_wipeout.dxf|713a7e6691d6647f1e1c038ffbea3cda32949aaa2e30e7dc614d76b6b691d5f3"
  "LWPOLYLINE-OCS.dxf|b777275065c02e9afde9bbadc500f663095b72ed78f074c893a2f6ecf6b89201"
  "additional-entities.dxf|04dfba0307cf30e1f22eb4c6bdaf06780aaa8ede14f5c40c836ddcba6002788a"
  "assorted.dxf|c0226925e3ca9b896def206af49c7364b80bbc9154b019da3937e68ee6ae701d"
  "attrib-nested.dxf|969457991f061563b22d5e2cdc5a6b10c809b2acc103fd9d4343b8ca7d40ef11"
  "attrib.dxf|fe75d29270b849df8981e4d41fdf546e5e86f49ede81eacabf2fbe74f894f2fc"
  "bin_dxf_r12.dxf|1e7a904d67bc7036bd3f78a6273cdf28124ba7e8b731604c0593288182f2aa0e"
  "bin_dxf_r2000.dxf|bdbe44e042bc6f56fbf5bd4fde0053fa1b82dcf90305f21a521a7b70d2c37320"
  "block-basepoint.dxf|79ae8c3a7daec34d4f31ff04a266d9e4c3ed782b2ec96ad72d49771e536d3754"
  "block-hidden-entities.dxf|419c155e51a7780a19a62d89324fe82b2551ad263ca6424b26b50d93fde5ff74"
  "block-insert-order.dxf|7058b1b7a19ce2b6d9e728c0f71aa48302b9c1ca46da1fb0c117aab639b468ba"
  "byblock-bylayer-new.dxf|d3738953840d72c565f99abd75ad4bea78d509d59cc066b3076f7a29fa5601da"
  "byblock-bylayer.dxf|6b0ca98257f5c4bcddcbbf9cdd0ae3f5dfe510af45d5d4388815a560310cf0a1"
  "circle.dxf|a843aca9c19c16a9398551b035f6817b1b4b6aae958d176569f0a59910bad6f2"
  "closed_polyline_with_bulge.dxf|5863e2b676c227be5f5dc00e831657c5ea1ff2d88f9d53443e7519cff0773d6e"
  "clusterfuzz-testcase-minimized-dxf_fuzzer-5400376672124928.dxf|25ca8e9be611bf05f78816c2361fecac491d4f3f561ff8b1be1b62687c1eb1eb"
  "clusterfuzz-testcase-minimized-shape_fuzzer-6126814756995072.dxf|ba1f2186b6f28e085e5beb510b06bce945d35c3fa8b34e504448c30ea67953e2"
  "dimension-entities-only.dxf|9f9d83683e8a9293d49db1ebfb30a84287f8326a502d7eb93a4ac3acc8c062ed"
  "dimension.dxf|541d9283a9db397a9f3d2043fde879867958cd351a608dc0fd2cc31fcf2041c8"
  "ellipse_z_extrusion_minus_1.dxf|213bc73e32b2c2eaf916524acf9e358ff6b2cc11340dee914bf7ebdb3559262d"
  "elliptical-arc-hatch-min.dxf|daa87be8d8f3a4b2d60013ce8dcc1249dd5b7dd016a0f3edc8bb9fddb5087db8"
  "entities_only.dxf|e5042775846ef1378f4701e134a234673a3aabac24eb39d02c728aaa51f183e1"
  "frozen-off.dxf|fc3054f976d95161e4a13724e46ebc3c3c9d1108064bcb875e51f58982adc0cc"
  "hatch.dxf|84a830727109d0371e1ba156105e635440514782ed5c6838cac3b593f0b5b3e6"
  "hatch_as_multipolygon.dxf|f14c1d4cad64035c4857a2214b6798300149314509e8ca8b9ad007911a4c2ba2"
  "hatch_pattern_generated_by_gdal.dxf|da2229319f8963806c582b0ea4c82be3074abe23e18548b3313a4df337c4328c"
  "header_extended.dxf|b929894a20ccc5b6332cd1212a8b0c88ea86c78e3c275a7381a7dbc11518a4cf"
  "insert-recursive-pair.dxf|c50903b56d87946ad42f6d037e94c8b47da7cf48e61cc090f44a0a8c45d7a5c2"
  "insert-too-many-errors.dxf|0f5d481ccad6f9b39b6d6d04d3565ae9a3e26cabdc46d1ecb7b140b827244a0a"
  "insert_only.dxf|f4d393d14688605db21c9e59ea6caa4c1baaa8043e61b3f71e77e1d2830e9603"
  "insert_only_col_count_zero.dxf|6a4806ab9a93db656d04d9f66aea9be106c93fcc584a6d9ee6f9c1fe24dfcefb"
  "leader-mleader.dxf|5ed87163c08b2d2dd08d2a189ab0a42faa36b5d358144980dfd24159a4273538"
  "linetypes.dxf|69671125b99a2a5abf048cd7e9c880b5477cd90589cc7d3255427a4159e21701"
  "lwpolyline_smooth.dxf|493a352db8ac29043aeb6c500418e298d86889b71b88f4463f2a0f4f6d3deb38"
  "mtext-ocs-reduced.dxf|b394bc388aa5edab1d0def8eb7853f4610fdebd3d6cb4434182410589c57b652"
  "ocs2wcs1.dxf|59ac900011b83aa0dd332eabce31e2e8aefe3d4b2333426cfa0356250da68dfe"
  "ocs2wcs2.dxf|11f070177bc1fc5ec8efe0bfc3ce36af987ee5ea27d0f45b38c45e666f992dd9"
  "ocs2wcs3.dxf|e57e3227f6ccee02917f12404dcc9950588142e339a478946a045b7c470ed11e"
  "polyline_smooth.dxf|b41de4f6991a2b469ba205aee97743d5c13b4b8494af0ecceab56a142cb99d74"
  "solid-less-than-4-vertices.dxf|fb1d8eb74d25caddb6c0b14fa6cb4d4036acde9baba520dff7c5a7f1316db683"
  "solid-vertex-ordering.dxf|ab65aa3823e385c52c1fde7f15e0deadc6f4c12f1cb26431111cd5ff977ec1da"
  "solid.dxf|ff8355d18f5cd91c9f0e98e802c5835fee0ea38685c668f8f8a96311f2184404"
  "spline_closed.dxf|623d2d20d75180290edda0c5d48cc08b43bdfac5cf9d627b2c1c3239a91cd100"
  "spline_qcad.dxf|b9ab3ec8070b546e9248139ad3238db95be1abfddbc2b7c0b36fd0c5dfa8f58c"
  "spline_weight.dxf|2912d57746bddc01570755d4275073d014433042fd5e20635c9edcdfa683941f"
  "spline_with_very_close_neg_to_zero_knot.dxf|e97526865ae10212fe74c97e135874896ea7ddfbb3f4a778e06534354d03198c"
  "text-block-transform.dxf|16d51c8403b6e98711a5973ac2abaac9008790d14bed9ff5b69cca8a3665744a"
  "text-fancy.dxf|8e88d8f184515581605ec0e3542d40e06d9a373603f9ab5c5885b635f8dde0a5"
  "text.dxf|1e548a289643fbc6a12eff2e79ed8f748b6a25e2f9d8f7f1a1f73e245e2b160d"
  "transparency.dxf|18ced742b40621e5315e29faf82168b8f6ff56c8c36d703505e481ea03382f8d"
  "utf-8.dxf|952ae219659c70ff82b2c5c6a2ceeedb8b7387ca6ed2ad8551beb580453e5838"
  "wipeout.dxf|fd00f6651b422cd08cf0946552bc8e0605176dea9c70e3baf0b3b4061cd0724a"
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

fid_status=0
compare_fids() {
  python3 -I "$(dirname "${BASH_SOURCE[0]}")/compare_fids.py" "$@" || fid_status=3
}
