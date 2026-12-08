# 3D Tiles

When a layer is configured, Porter automatically exposes the content via a 3D Tiles endpoint.

```
GET /{layer_id}
```

## Response

`200 OK` · `application/json`

The response body is a 3D Tiles 1.1 tileset document.

## Structure

A layer's tileset is a tree: tiles Porter builds above the layer's packages
(`sourceS2ContentPackageLevel`), and the packages' own tiles below them. Clients
follow it from the root; the paths are relative to the server.

| Path | What | `Cache-Control` |
| --- | --- | --- |
| `/{layer_id}` | The root: a tile over the layer's coverage, whose content is the rest of the tree. It carries the layer's tileset metadata, metadata schema and extensions, and declares `MAXAR_grid`. | `max-age=24` |
| `/{layer_id}/{hash}/tileset.json` | The top of the tree: a tile per S2 face the coverage touches. | `max-age=31536000, immutable` |
| `/{layer_id}/{hash}/t/{face}/{level}/{col}/{row}.json` | A tile Porter builds, for an S2 cell above the package level: its height range (see [Heights](/guide/layer-definitions#heights)), its cell in `MAXAR_grid`, and its children. | `max-age=31536000, immutable` |
| `/{layer_id}/{hash}/c/{token}/tileset.json` | A package's own tile for its cell, the top of the package's tiles, which can go as deep as the package does. For a package that isn't there, a stand-in (see below). | `max-age=31536000, immutable`; a stand-in `max-age=60` |
| `/{layer_id}/{hash}/c/{token}/…` | Anything in the package, as it stores it: tile JSON, content, textures and models, still compressed for clients that accept the encoding. | `max-age=31536000, immutable` |
| `/{layer_id}/{hash}/bgc/…` | Base globe content: terrain above the layer's content levels. | `max-age=31536000, immutable` |
| `/{layer_id}/{hash}/properties.schema.json` | A vector layer's features' properties schema, where its metadata's `propertiesSchemaUri` points. | `max-age=31536000, immutable` |

Everything under `/{layer_id}/{hash}/` is cached for a year (`max-age=31536000`,
`immutable`): browsers and CDNs reuse it without asking Porter again. That's
safe because the hash changes whenever the layer's tiles would (its definition
or `version`, where its heights come from, or the tiles Porter builds), giving
new tiles new URLs. The root names the current hash, so it's cached for 24
seconds only, and clients follow a new hash within about that long. 404s are
cached for a minute (`max-age=60`).

A layer's coverage can name cells some of whose packages aren't there. For
those, `c/{token}/tileset.json` is a stand-in rather than a 404: a tile for the
package's cell, with no children and a geometric error of 0, whose content is
the base globe's tile for the cell (`../../bgc/…`) in terrain layers with a
base globe, and none otherwise. Clients that refine by replacement draw a
tile's children only once all of them have loaded, so a 404 would keep the
package's siblings from being drawn. Stand-ins are cached for a minute, like
404s, so a package added later is served soon.

Layers with content transforms are built differently below the package level:
Porter builds their tiles too, down to the content level or the transform's
`tileLevel`, and their content at `c/{token}/{face}/{level}/{col}/{row}.glb`
from the source.

## Model bundles

A GeoJSON layer whose points place models (`OWT_MDL`) can serve every model
the points in a cell place as one response, so a client reads a cell's models
in one request rather than one request per model. `/layers` gives such a
layer's bundle level as `modelBundles: { "level": 14 }`, and its
`modelBundleLevel` sets it.

```
GET /{layer_id}/{hash}/c/{token}/{face}/{level}/{col}/{row}.models
```

The bundle sits beside the layer's GeoJSON content: for a content tile
`…/c/34694/1/12/3414/3278.geojson`, the bundles at level 14 are
`…/c/34694/1/14/{col}/{row}.models` for the 16 level-14 cells in it.

`200 OK` · `application/zip` · `Content-Encoding: identity` · cached like tiles

The body is a small 3TZ: each model's archive entry as the package stores it
(zstd, usually), under its path in the package's archive
(`models/Population/Building/<uuid>.glb`, where the points' `OWT_MDL`
resolves), and the `@3dtilesIndex1@` index as its last entry. A cell without
models has an empty bundle. Textures aren't bundled: they repeat across cells,
and are read by their URLs. A level other than the layer's, a cell outside the
package, or a layer without bundles is a 404.
