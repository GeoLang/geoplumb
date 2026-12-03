# Geoplumb

[![CI](https://github.com/GeoLang/geoplumb/actions/workflows/ci.yml/badge.svg)](https://github.com/GeoLang/geoplumb/actions)
[![License: AGPL-3.0](https://img.shields.io/badge/License-AGPL--3.0-blue.svg)](LICENSE)

Geoplumb is a pull-based geospatial compute engine. Build a graph of sources and
transforms, then request a window at a target resolution. The engine reads and
computes the chunks that window needs for raster, vector and point cloud data.

## Quick start

From a checkout, run an XYZ hillshade tile server over a synthetic elevation model.

```sh
cargo run --release -p geoplumb --example tile_server
```

From a second terminal, save one PNG tile over the example's Alpine terrain.

```sh
curl -fsS http://127.0.0.1:8477/10/532/360.png -o hillshade.png
```

Set `GEOPLUMB_DEM` to a local DEM to serve your own data.

## Documentation

- [Sources and operations](docs/reference.md#elements)
- [HTTP server, tiles and export](docs/reference.md#serving)
- [CLI and Python usage](docs/reference.md#command-line)
- [Rust library](docs/reference.md#library) and [build features](docs/reference.md#build)
- [Architecture](DESIGN.md) and [GDAL parity](docs/gdal-parity.md)

## License

AGPL-3.0-or-later. `crates/geoplumb/src/caps.rs` and `crates/geoplumb/src/solver.rs` are adapted from glass2glass and remain MPL-2.0.
