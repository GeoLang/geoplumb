#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")"
osmium cat -O fixture.osm -o fixture.osm.pbf
