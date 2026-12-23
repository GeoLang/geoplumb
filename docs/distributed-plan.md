# Running geoplumb across machines

A checked box is built and in `DESIGN.md`, an unchecked one is not.

A chunk is a function of its key alone: the graph hash, the node, the
ladder level, the tile index and the pull time. The graph hash covers every
element's `identity()`, which the `Source`, `Transform` and `Fanin` traits
require to be stable across processes, and the disk tier's file format
already holds all four chunk kinds. So every machine running the same layer
file can compute any chunk, and a chunk one machine computed is valid on
every other. Distribution needs no scheduler: the pulled windows are the
work list.

## 1. Sharded batch jobs

`materialize`, `export::write_cog` and `geoplumb pyramid` loop over a chunk
or tile grid. `--shard <i>/<n>` takes one of `n` disjoint parts of it, so `n`
machines, a Kubernetes indexed Job say, each write a part. Vector pyramid
tiles are separate files and need nothing more, and a part is every tile
whose index is `i` modulo `n` in the loop's order. A png below the top zoom is built from the four tiles one zoom
up, so raster shards write the top zoom and one `--overviews-only` process
builds the zooms below from their files. A COG is one file, so a sharded
export writes each shard's tiles to its own file and a final step assembles
them, or each shard exports one region of the grid. Halos at shard edges are
computed twice. So is every chunk that tiles of two shards share. With raster
tiles taken modulo `n` that is most chunks, and 4 shards were 1.11 times as
fast as one process. A raster part is therefore a contiguous run of tiles,
which made 4 shards 2.80 times as fast. `proofs/pyramid-shard.sh` measures it.

## 2. Replicas sharing a chunk store

The disk tier becomes one implementation of a chunk store, and an object
store (S3, GCS, a shared filesystem) another, keyed as files are today:
`geoplumb-<graph hash>/<node>/<level>/<ix>/<iy>/<time>`. Replicas behind a
load balancer then reuse every chunk any of them computed, and a restart
loses nothing. tiletopia already depends on the `object_store` crate (0.14),
the first candidate for the backend.

Three rules change:

- The in-flight table stays per process, so two replicas missing the same
  chunk at once both compute it.
- The disk tier deletes a time-varying node's files at open, because a
  time-keyed chunk can go stale. On a shared store one replica starting would
  delete every replica's files, so those objects take an expiry time
  instead.
- `Engine::invalidate` drops entries on one machine. Across replicas it is
  broadcast, and the store key gains a generation number per node so a
  replica never reads an object written before the invalidation.

## 3. Chunks routed to an owner

Consistent hashing over the chunk key gives every chunk one owning machine.
`Engine::chunk` computes a chunk it owns and fetches any other from its
owner, with the disk tier's format on the wire. The in-flight table is then
cluster-wide, and each chunk is computed once. Ownership can also follow
element kind: `ModelWindows` chunks owned only by machines with a GPU, so a
CPU front end serves tiles and GPU workers run the models. Worth building
when step 2 measures duplicate work, or when GPU placement is needed.

## Limits

- Region transforms, `Viewshed` and the four hydrology ops, compute one
  region per level, so a region runs on one machine. `RegionTooLarge` still
  bounds it.
- `stac` search caches and onnx session pools stay per machine.

## Phases

- [x] `--shard <i>/<n>` on `geoplumb pyramid`, and `--overviews-only`.
- [ ] `--shard <i>/<n>` on `geoplumb run`.
- [ ] A chunk store trait over the disk tier, and an object store backend.
- [ ] Expiry for time-varying objects, generations, broadcast invalidation.
- [ ] Chunk ownership by consistent hashing, fetch over RPC.
- [ ] Ownership by element kind for GPU workers.
