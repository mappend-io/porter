# Caching behavior

All file I/O routes through the `ResourceLoader` to enable use of either
`file:` or `s3:` URIs. To keep performance reasonable when using relatively
high-latency S3 source data, Porter maintains several bounded in-memory caches.
Most use QuickCache, which evicts with a CLOCK-PRO-style policy.

- **Range readers** (QuickCache, up to 8k instances). Local readers are cheap
  to create (an open and a stat) but hold an open file handle while cached, so
  size your file descriptor limit accordingly. S3 readers are opened with a
  single suffix-range `GetObject` for the last 2MiB of the object, which gives
  its size, and the whole blocks in it are added to the block cache. Archives
  are read from the end first, so their footer is already cached once the
  reader is open. Caching readers avoids that request on every read.
- **Archive indexes** (QuickCache, ~2GiB). Built from the `@3dtilesIndex1@`
  entry of each 3TZ archive the first time it is opened, and used to look up
  files inside the archive by path hash. The index is fetched in one request
  and cached separately from blocks, so block churn doesn't evict it. When a
  viewer requests the tile above a layer's packages, Porter opens the archives
  of the packages under it in the background (or, for layers with content
  transforms, a tile between the package and content levels opens its own
  package), so the index is usually loaded before the package's first request
  arrives.
- **Block cache** (QuickCache, `BLOCK_CACHE_SIZE`, default `2GiB`). S3 objects
  are read in 1MiB blocks, which are cached and shared across all readers. This
  is where most memory goes; make it as large as your hardware allows. The
  block size is tuned for AWS S3 and gives useful read-ahead, which cuts down
  the number of requests to S3. Reads larger than ~17MiB bypass the block cache
  to avoid polluting it. Local files are not block cached.
- **Archive entry cache** (QuickCache, `ENTRY_CACHE_SIZE`, default `1GiB`).
  Content transforms that read many small entries at once, such as inlining
  referenced models, bypass the block cache. A tile's models are scattered
  throughout their archive, so whole blocks would mostly hold unrelated
  entries. Instead each entry is read as an exact byte range (from its offset
  in the archive index to the next entry's), with entries close together
  sharing a request, and the still-compressed entries are cached here.
- **Raster sources** (moka, `RASTER_SOURCE_CACHE_SIZE`, default `512MiB`).
  Imagery, elevation and class tiles are cut from 2048x2048 source rasters,
  each overlapping many output tiles. A decoded source (12MiB of pixels for
  imagery) is kept and shared, and concurrent tiles that need the same source
  wait for one decode. Missing sources are remembered too, since every tile
  overlapping one would otherwise look for it again.
- **Vector sources** (moka, `VECTOR_SOURCE_CACHE_SIZE`, default `512MiB`).
  [Vector tiles](/api/vector-tiles) are cut from a layer's GeoJSON source
  tiles, each of which reaches into several tiles at every zoom. A source tile
  is read as an exact range of its archive, like referenced models, parsed
  once, and kept with its points already projected, in about half the memory
  of its JSON for a navmesh tile. Which source tiles reach into a tile is
  read from each package's tileset, whose tiles bound the features they
  hold, and kept (up to 64MiB of them): a package that isn't there is
  remembered for a minute.
- **Vector tiles** (moka, `VECTOR_TILE_CACHE_SIZE`, default `256MiB`). Tiles
  are built a block at a time (up to 16 neighbors), when a client reads the
  block's directory from the layer's PMTiles archive, and kept gzipped for the
  requests for the tiles that follow. A block built again later is the same
  bytes. Building a block of an S3 source also reads the source tiles of the
  ground around it, eight times as many, into the archive entry cache: still
  compressed, a twentieth of what they take parsed, and there when a view
  moves on to them. Blocks built where a package is missing are kept for a minute, and
  the missing package itself is remembered for as long, so a layer that covers
  the world isn't looking for the same absent packages on every request.
- **Overlays** (moka, up to 512MiB of sources and 64MiB of tiles). An
  [overlay](/api/overlays)'s source files are read whole and kept parsed,
  with its names laid out in each language asked for and where they go at
  each zoom, and the tiles drawn from them are kept as PNG. Its fonts are
  kept too, up to 256MiB of them.
- **Base globe heights** (moka, up to 300k tiles). The heights of each base
  globe tile, by cell, from the base globe tileset files read for the tiles
  Porter builds. A global base globe down to L7 is about 131k tiles.
  Porter opens every layer's base globe when it starts, in the background:
  opening an archive reads its whole index (22MB for the OWT base globe, 919k
  files: seconds from S3), which would otherwise fall on the first request for
  a layer's tileset. It logs `Opened base globe <uri> in <n>s`.
- **Layer definitions** (moka, up to 4096 layers from up to 1024 config
  files, TTL `LAYER_DEFINITION_TTL`, default `5m`). A config file is a layer
  definition, or an instance of a template with all its layers. They are
  always read fresh from the source, skipping the reader and block caches, so
  an updated definition takes effect once its TTL expires.

# Response compression

Responses are compressed when the client sends an `Accept-Encoding` that
allows it, preferring zstd over gzip, at the fastest compression levels.
Combined models and GeoJSON compress roughly 4x. PNG and JPEG tiles are already
compressed and are sent as-is.

Files read from 3TZ archives are usually compressed already (deflate, or zstd
in newer data). When no content transform applies and the client accepts the
archive's encoding, the compressed bytes are sent as they are: zstd entries as
`Content-Encoding: zstd` (when their window is at most 8MB, per RFC 9659), and
deflate entries wrapped as `Content-Encoding: gzip`. Otherwise they are
decompressed, and compressed again if the client accepts another encoding.

# HTTP caching

Tile, content, raster and overlay responses are addressed by layer or overlay hash, so
successful ones are sent with `Cache-Control: public, max-age=31536000, immutable`. So are
ranges of a layer's PMTiles archive, except where a package is missing: those
are cached for a minute, like a 404. Layer
lists and root tilesets use `public, max-age=24`. Missing data (404) is cached
for a minute, so clients and CDNs asking again for an area without data don't
send Porter back to the source each time. Other error responses are sent with
`Cache-Control: no-store`, so a failed source read is retried rather than
cached.

The viewers' static files are cached too: files with a hash in their name are
immutable, the rest carry an `ETag` and revalidate.

Porter tells missing source data apart from failed reads. Missing data is a
404 for content, and an empty tile or tileset where Porter generates the tile
(rasters, and referenced models with a `tileLevel`), since that is the correct
answer for an area without data. A package that isn't there is neither: its
tileset is a [stand-in](/guide/layer-definitions#tiles), a tile without
children, cached for a minute like a 404, so that clients still draw the
packages beside it. Any other failure is a 502, and raster tiles
fail rather than being served with the sources that couldn't be read.

On S3, a missing object is only distinguishable from a failure if Porter has
`s3:ListBucket` on the bucket: without it, S3 answers 403 for missing objects,
which Porter treats as a failure, so areas outside a layer's data would be 502s.
See [Deploying with S3](/guide/usage#deploying-with-s3) for the permissions
Porter needs.
