# Vector tiles (PMTiles)

When a layer's content is GeoJSON, Porter serves its features as Mapbox Vector
Tiles in a [PMTiles](https://docs.protomaps.com/pmtiles/) archive, for MapLibre
GL JS and other clients that read PMTiles over HTTP.

```
GET /pmtiles/{layer_id}/{hash}.pmtiles
Range: bytes={first}-{last}
```

`/layers` gives the URL, with the layer's current hash, as its
`features_pmtiles_mvt` endpoint.

The archive is not stored anywhere, and nothing is built ahead of time. Porter
answers each byte range as if the file existed, cutting tiles from the layer's
source GeoJSON when a client reads the part of the file they are in. See
[How the archive is laid out](#how-the-archive-is-laid-out).

## Response

`206 Partial Content` · `application/vnd.pmtiles`

The bytes of the range, with `Content-Range`, `Accept-Ranges: bytes` and an
`ETag` of the hash. Ranges are never compressed in transit: the tiles and
directories in them are gzipped already.

| Request | Response |
| --- | --- |
| `GET` with a `Range` | `206`, and the range's bytes. A range longer than 8MiB, or one that crosses more than four tiles or tile directories, is answered up to that point, and `Content-Range` says where it ends. |
| `HEAD` | `200`, with the file's size in `Content-Length`. |
| `GET` without a `Range` | `400`. The file is petabytes long, nearly all of it empty. |
| A range outside the file, or not in bytes | `416`, with the file's size in `Content-Range`. |
| A hash that isn't the layer's current one | `404`. Read `/layers` again for the new URL. |

## Using it

In MapLibre GL JS, with the [pmtiles](https://www.npmjs.com/package/pmtiles)
library:

```js
import { Protocol } from "pmtiles";

maplibregl.addProtocol("pmtiles", new Protocol().tile);

const layers = await (await fetch("http://localhost:3200/layers")).json();
const layer = layers.items.find((layer) => layer.id === "my-dataset.Navmesh.Navmesh64mSrf");
const endpoint = layer.endpoints.find((e) => e.type === "features_pmtiles_mvt");

map.addSource("navmesh", { type: "vector", url: `pmtiles://${endpoint.uri}` });
map.addLayer({
    id: "navmesh",
    type: "fill",
    source: "navmesh",
    "source-layer": "Navmesh64mSrf",
    paint: { "fill-color": "#3498db", "fill-opacity": 0.4 },
});
```

A page on another origin needs `--cors-origin` set. Porter then exposes the
`ETag` and `Content-Range` headers to it, which the library reads.

The bundled [MapLibre viewer](/guide/usage) draws its feature layers this way.

## Tiles

- **Zooms.** The deepest zoom is the one whose tiles are about the size of the
  source tiles: 14 for S2 level 12 sources, 15 for level 13. Clients draw
  closer views from it. The lowest is two zooms out from that (12), where a
  tile is cut from a few dozen source tiles. `vectorTileMinZoom` and
  `vectorTileMaxZoom` in the
  [layer definition](/guide/layer-definitions) change them: a sparse layer,
  like boundaries, can be served from zoom 8. A tile that would be cut from
  more than 1,024 source tiles is left out, and logged at `warn`.
- **Layer.** Each tile has one layer, named after the source layer
  (`Navmesh64mSrf` for `Navmesh/Navmesh64mSrf`), or after the layer's id when
  its source has no such name. The archive's metadata lists it in
  `vector_layers`, with its fields from the layer's `propertiesSchema` when it
  has one.
- **Features.** Every feature of the source, with all its properties, or
  those the layer's `vectorTileProperties` keeps. Numbers, strings and
  booleans keep their types; arrays and objects are carried as JSON text;
  nulls are left out. A feature's `id` is kept when it is a whole number.
- **Features that can't be told apart are one feature.** Source features of
  one geometry type with the same `id` and the same properties become one
  feature in a tile, with all their geometry: every triangle of a navmesh with
  one terrain type, or the pieces of a boundary that its source cells cut it
  into. A zoom 12 navmesh tile is then about 30 features rather than 60,000,
  in under half the bytes, and less for a client to go through. Features with
  identifiers of their own, like roads and buildings, stay as they are.
- **Geometry.** In a 4096 unit grid, clipped 64 units past the tile's edges.
  Polygons smaller than a grid unit, and lines shorter than one, are left out
  of that zoom. Nothing is simplified or merged.

A package holds each feature whole, in the source tile of one S2 cell: a road
reaches a little past its cell, and a boundary across most of its package.
Porter finds the source tiles a tile needs from each package's own tileset,
whose tiles bound what they hold. A feature that spans packages is cut at
their edges, a piece in each: with the same properties, the pieces are one
feature in a tile, though still drawn as the pieces they are, with an edge
where the packages meet.

### What a tile costs

Each zoom below the deepest holds four times the features per tile. Measured
on a pack near Taichung, per tile, gzipped:

| Layer | Zoom 14 | Zoom 13 | Zoom 12 |
| --- | --- | --- | --- |
| Navmesh 64m | 6KB, 1,300 triangles | 15KB | 45KB, 15,000 triangles |
| Navmesh 32m | 15KB, 4,300 triangles | 47KB | 155KB, 60,000 triangles |
| Roads | 125KB | 320KB | 715KB |
| Roads, without `UFI` and `FUFI` | 22KB | 54KB | 110KB |
| Building surfaces | 160KB | 475KB | 1.4MB |
| Building surfaces, without `UFI` and `FUFI` | 72KB | 190KB | 520KB |

Roads and buildings are large because every feature carries its identifiers
(`UFI`, `FUFI`), which don't compress. A layer's
[`vectorTileProperties`](/guide/layer-definitions) can leave them out: road
tiles are then a sixth the size, and built in a third of the time, since
roads that differ in nothing else become one feature. A tile over 4MiB
gzipped is left out, and logged at `warn`: raise `vectorTileMinZoom` for a
layer that dense.

## Drawing it smoothly

What a dense layer costs a MapLibre GL JS client is mostly in how it's drawn.
Measured on the tiles above. The bundled viewer draws outlines this way, and
otherwise leaves MapLibre as it comes, to show what any client gets:

- **Use more than one worker.** MapLibre prepares tiles on a single worker
  unless told otherwise (outside Safari), so a view's tiles wait in line.
  `maplibregl.setWorkerCount(6)` before the map is made brought a first view
  of a navmesh from 2.8s to 0.7s.
- **Outline polygons with the fill layer.** A `line` layer over polygons
  costs about twice what their `fill` does: 105ms of the 155ms a zoom 12
  navmesh tile took a worker. `fill-outline-color` draws a pixel-wide outline
  from what the fill already has. Give a line layer a `minzoom` of the
  deepest zoom if wider outlines are wanted close up.
- **Serve it over HTTP/2** where imagery or elevation tiles come from the same
  Porter. Over HTTP/1.1 a browser has six connections to a host, and slow
  raster tiles hold them while vector tiles wait. Porter speaks HTTP/2 when it
  has a TLS certificate, as do CDNs in front of it. Over HTTP/1.1, holding
  MapLibre to four image requests at once (`MAX_PARALLEL_IMAGE_REQUESTS` and
  `MAX_PARALLEL_IMAGE_REQUESTS_PER_FRAME` in `maplibregl.config`) leaves two
  connections free of raster tiles.

## Caching

The URL has the layer's hash in it, so responses are sent with
`Cache-Control: public, max-age=31536000, immutable`, like the layer's 3D
Tiles. The hash changes with the layer's definition or `version`, with the
zooms, and with a Porter release that builds tiles differently. `/layers` has
the current URL, and is cached for 24 seconds.

A range built where a package is missing is cached for a minute instead, like
a 404, so a package added later shows up. A client that already holds the
directory for that area keeps the old one until it reloads.

Change a layer's `version` when the data under it changes. A directory says
how long each tile is, and clients and CDNs keep directories: tiles rebuilt
from other data under the same URL would be read at the old lengths.

## How the archive is laid out

A PMTiles client reads the header and root directory (the first 16KiB), then
directories that give a tile's offset and length, then the tile. Porter lays
the file out so that only the last directory depends on the data:

- Every tile has its own 4MiB slot in the file, so a tile's offset follows
  from its z, x and y, and a range in a slot names its tile.
- Tiles are listed in directories of *blocks*: at the deepest zoom, the 16
  tiles under one tile two zooms out. A block is 4 tiles one zoom out, and a
  single tile beyond that. Reading a block's directory builds its tiles, since
  the directory has their lengths. They are kept in memory, so the requests
  for the tiles that follow are answered at once.
- The directories above those only point further down, at fixed offsets, and
  are computed.

A view at the deepest zoom covers a few blocks, so it costs a few directory
requests, each building 16 tiles from the source tiles that reach under them
(25 or so of a layer that covers the ground), and then one request per tile.
Building a block also starts reading the source tiles of the ground around it
from S3, so that a view that moves on finds them already there. A block with no
features has a directory with one entry, an empty tile, since a directory can't
be empty.

Every range of the file reads the same however it's cut, with zeros between
its parts, so a client that reads in fixed chunks rather than tile by tile
gets the same file. Tile directories are 1MiB apart, so an aligned chunk up to
that size holds one of them, not many blocks' worth of tiles to build. That
includes CloudFront's: with caching on, it asks Porter for 1MiB around the
range a client wants.

Tiles are built to be the same bytes every time, on every Porter of the same
build, since a directory can outlive the tiles it lists in a cache.
