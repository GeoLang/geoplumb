otb_directory=${OTB_DIR:?set OTB_DIR to the directory of Orfeo ToolBox 10.0.0, unpacked from its binary package}

# run_otb <application> <argument>... runs otbcli_<application> without changing this shell's gdal
run_otb() (
  application=$1
  shift
  set +u
  source "$otb_directory/otbenv.profile" >/dev/null 2>&1
  "otbcli_$application" "$@"
)
