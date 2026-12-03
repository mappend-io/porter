# 3D Tiles

When a layer is configured, Porter automatically exposes the content via a 3D Tiles endpoint.

```
GET /{layer_id}
```

## Response

`200 OK` · `application/json`

The response body is a 3D Tiles 1.1 tileset document.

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
