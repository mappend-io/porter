# Layer definitions

The layer config folder (`--layer-config-uri`, a directory or S3 prefix) holds a
JSON file per layer definition, named after its layer: `my-layer.json` defines
`my-layer`. Names use only letters, digits, `-` and `_`. The folder can also
hold [instances of templates](#templates-and-instances), files that each define
every layer of a dataset, named `{file}.{layer}`, and a `templates/` folder of
templates. A file with `overlay` in it is an [overlay](/api/overlays), not a
layer: borders and names drawn from vector files.

The layer definition describes how the virtual layer exposed by Porter should
locate source content. To accomplish this, several key elements are necessary:

- `sourceUriContentTemplate`: An `s3:` or `file:` URI pointing to backing source
  data. This is a templated string, the `{CONTENT_ROOT_TOKEN}` is replaced by
  the S2 token at the `sourceS2ContentPackageLevel`.
  - See [URI notes](/guide/usage#uri-notes) for more details
- `sourceS2ContentPackageLevel`: All tiled source data must exist at this
  uniform S2 level
- `sourceS2ContentMinLevel`: The lowest level of complete content in source data
- `sourceS2ContentMaxLevel`: The highest level of complete content in source
  data. Layers whose tiles are their packages' own (see [Tiles](#tiles)) take
  their tiles' levels from the packages: these two only set where the base
  globe stops backfilling and which level the OGC API Features endpoint reads.
- `sourceS2ContentExtension`: Either `glb` or `geojson`
- `sourceS2ContentCoverageTokens`: An array of S2 tokens describing the area
  covered by source data. This *could* be each populated S2 L7, but it is better
  to provide a normalized cell union to roll up larger areas with fewer tokens.
  Use `["1", "3", "5", "7", "9", "b"]` to represent the entire globe.
- `baseGlobeTerrainUri`: Optional, only use for terrain layers. This provides
  backfill for lower S2 levels for navigation, and heights for the tiles Porter
  builds (see [Heights](#heights)).
- `heightsLayer`: Optional. A layer whose base globe gives heights to the tiles
  Porter builds for this one, like a terrain layer for a vector layer, e.g.
  `"heightsLayer": "my-terrain"`.
- `heightsBelow`, `heightsAbove`: Optional margins in meters around those
  heights, `500` and `1000` by default. Set them lower to tighten the tiles.
- `rootGeometricError`: Porter does not touch source data until a viewer requests
  it. This hint helps populate the virtual tileset ancestors above the content:
  the geometric error at level `n` is `rootGeometricError / 2^n`. Below the
  package level, the packages' own geometric errors apply. A tile's geometric
  error mustn't be above its parent's, so set it to no less than a package's
  root tile's geometric error times `2^sourceS2ContentPackageLevel`: best,
  exactly that, so the two meet.
- `tilesetExtensionsRequired`: Set to `["MAXAR_content_geojson"]` if exposing a
  vector dataset, otherwise leave it as an empty array
- `tilesetExtensionsUsed`: Extensions the root tileset uses, besides
  `MAXAR_grid`, which Porter adds: every tree it serves names its tiles' S2
  cells.
- `tilesetRootProperty`: The root tileset's `extensions` and `extras`, e.g.
  terrain's `{ "extensions": { "VRICON_class": { … } } }`.
- `version`: Any number. Changing it changes the layer's hash, so clients fetch
  new tiles when the data under a layer changes.
- `tilesetMetadata`, `tilesetSchema`: Optional. The root tileset's `metadata`
  and metadata `schema`, as a package's tileset has them. In the metadata,
  `{PROPERTIES_SCHEMA_URI}` is where `propertiesSchema` is served.
- `propertiesSchema`: Optional. A vector layer's features' properties schema,
  as packages hold them in `extensions/MAXAR_content_geojson/properties/`.
- `modelBundleLevel`: Optional, for GeoJSON layers whose points place models
  (`OWT_MDL`): serve each cell's models at this level as one bundle (see
  [Model bundles](/api/3d-tiles#model-bundles)). At or below the content level;
  14 suits buildings.
- `vectorTileMinZoom`, `vectorTileMaxZoom`: Optional, for GeoJSON layers: the
  Web Mercator zooms of the layer's [vector tiles](/api/vector-tiles). By
  default the deepest is the content level plus 2 (14 for level 12 content,
  whose tiles are about the size of zoom 14's), up to 15, and the lowest is
  two zooms out from it (12). A lower `vectorTileMinZoom` shows a layer from
  farther out, at four times the source tiles read and features sent per tile
  for each zoom: lower it for sparse layers like boundaries, raise it for
  dense ones. It can be at most six zooms out from the content level's zoom
  (8 for level 12 content), where a tile is over several packages: boundaries
  build in milliseconds there, and a navmesh not at all, since a tile that
  would be cut from more than 1,024 source tiles is left out.
- `vectorTileProperties`: Optional, for GeoJSON layers: which of the
  features' properties are in the layer's vector tiles. Name the ones to
  keep, `{ "include": ["F_CODE", "HGT"] }`, or the ones to leave out,
  `{ "exclude": ["UFI", "FUFI"] }`; not both. All of them if not given, and
  none with an empty `include`. Leaving out the identifiers each feature has
  of its own makes tiles several times smaller and quicker to build (see
  [what a tile costs](/api/vector-tiles#what-a-tile-costs)), and features
  left with the same properties become one feature in a tile. The layer's
  other endpoints still have every property.
- `description`: An optional string to include in the layer list.
- `assetId`: For emulation, a numeric ID for this asset. Be sure to use a unique
  value for each layer.
- `contentTransforms`: A list of content transformations to apply. Each entry
  is a transform name, or an object with the name and that transform's options,
  e.g. `{ "name": "inline_owt_referenced_models" }`. Unknown names or options
  are an error. Available transforms:
  - `inline_owt_referenced_models`: Source tiles are GeoJSON points
    referencing models (`OWT_MDL`); each `.glb` tile is served as one model
    combining every referenced model at its point.
    Options:
    - `tileLevel`: Serve tiles at this S2 level instead of the source content
      level (`sourceS2ContentMaxLevel`). Each tile holds the models whose
      points fall in its cell, and Porter builds the tile JSON from the source
      level down from the source points: only cells with models get a tile,
      bounded by their points (padded 200m horizontally for model reach, and
      by each feature's `HGT` vertically when present). Models still load at
      the distance set by `rootGeometricError`, but only near cells that have
      them, and each tile is smaller and arrives sooner. For example,
      `{ "name": "inline_owt_referenced_models", "tileLevel": 14 }` splits L12
      building tiles into up to 16 L14 tiles.
- `elevationRasterContent`: Path to Mapzen Terrarium-encoded RGB PNG or F32 TIFF
  rasters within the content, if present. If defined, a Mapzen Terrarium
  endpoint will be exposed. The tokens `{FACE}`, `{LEVEL}`, `{COL}` and `{ROW}`
  will be substituted. Example: `dtm/{FACE}/{LEVEL}/{COL}/{ROW}.tif`.
- `imageryRasterContent`: Path to imagery rasters within the content, if present:
  JPEG, WebP or PNG, each with an `.aux.xml` sidecar. If
  defined, a WMTS Simple endpoint will be exposed. The tokens `{FACE}`, `{LEVEL}`, `{COL}` and
  `{ROW}` will be substituted. Example:
  `imagery/{FACE}/{LEVEL}/{COL}/{ROW}.jpg`. Above the package level, the
  imagery comes from the base globe, at the same path.
- `baseGlobeImageryRasterContent`: Path to the base globe's imagery rasters,
  where it stores them differently from the content: OWT-O packages' imagery
  is `imagery/{FACE}/{LEVEL}/{COL}/{ROW}.webp`, and the base globe's `.jpg`.
  Defaults to `imageryRasterContent`.
- `classRasters`: Rasters of 8-bit class IDs within the content, like land use
  and land cover, by name. Each is exposed as its own WMTS Simple endpoint of
  PNG tiles colored by class, so one source can be served with different
  colors for different consumers. Each entry has:
  - `content`: Path to 8-bit grayscale PNG rasters with `.aux.xml` sidecars,
    with the same tokens as `imageryRasterContent`. Example:
    `lulc/{FACE}/{LEVEL}/{COL}/{ROW}.png`.
  - `colors`: Class ID to `#rrggbb` or `#rrggbbaa`. Classes without a color,
    and areas without source data, are transparent.

  Tiles are served at `wmts/{id}/{name}/{hash}/{z}/{x}/{y}.png`, listed in
  `/layers`. The hash changes with the colors or the layer's source, so edits
  reach clients despite the long-lived cache headers. Class rasters are left out
  of the 3D Tiles hash, so editing them keeps cached 3D Tiles valid. Example,
  with two of the OWT `owt_lulc` classes:

  ```json
  "classRasters": {
      "water": {
          "content": "lulc/{FACE}/{LEVEL}/{COL}/{ROW}.png",
          "colors": { "80": "#0064c8", "81": "#00c8ff80" }
      }
  }
  ```

  CesiumJS doesn't need this to show land cover on the 3D terrain: the terrain
  glTF already carries it (see the bundled viewer's `lulc` option in
  [Usage](/guide/usage)).

A sample layer definition:

```json
{
    "description": "A sample terrain layer",
    "sourceUriContentTemplate": "s3://bucket/prefix/{CONTENT_ROOT_TOKEN}/terrain.3tz",
    "sourceS2ContentPackageLevel": 7,
    "sourceS2ContentMinLevel": 7,
    "sourceS2ContentMaxLevel": 12,
    "sourceS2ContentExtension": "glb",
    "sourceS2ContentCoverageTokens": ["1", "3", "5", "7", "9", "b"],
    "baseGlobeTerrainUri": "s3://bucket/prefix/base_globe/terrain.3tz",
    "elevationRasterContent": "dtm/{FACE}/{LEVEL}/{COL}/{ROW}.tif",
    "imageryRasterContent": "imagery/{FACE}/{LEVEL}/{COL}/{ROW}.jpg",
    "rootGeometricError": 131072,
    "tilesetRootProperty": {},
    "tilesetExtensionsUsed": [],
    "tilesetExtensionsRequired": [],
    "tilesetMetadata": {},
    "tilesetSchema": {},
    "version": 0,
    "assetId": 0
}
```

A more complex layer that inlines referenced models:

```json
{
    "description": "A sampler layer with inlined building models",
    "sourceUriContentTemplate": "s3://bucket/prefix/{CONTENT_ROOT_TOKEN}/BuildingPnt.3tz",
    "sourceS2ContentPackageLevel": 7,
    "sourceS2ContentMinLevel": 12,
    "sourceS2ContentMaxLevel": 12,
    "sourceS2ContentExtension": "glb",
    "sourceS2ContentCoverageTokens": ["1", "3", "5", "7", "9", "b"],
    "rootGeometricError": 16384,
    "tilesetRootProperty": {},
    "tilesetExtensionsUsed": [],
    "tilesetExtensionsRequired": [],
    "tilesetMetadata": {},
    "tilesetSchema": {},
    "version": 0,
    "assetId": 1,
    "contentTransforms": ["inline_owt_referenced_models"]
}
```

A layer config folder with two layer definitions, an instance and a template:

```text
$ ls -R /layers
my-layer.json          → my-layer
my-other-layer.json    → my-other-layer
my-dataset.json        → my-dataset.terrain, my-dataset.Population.BuildingPnt, …
templates/
  my-product.json      → a template my-dataset.json could name
```

## Tiles

Above `sourceS2ContentPackageLevel`, Porter builds a layer's tiles itself,
one per S2 cell that the coverage tokens touch. From the package level down,
a layer's tiles are its packages' own: Porter serves each package's tile for
its cell at `c/{token}/tileset.json`, and everything under it as stored. Bounding
volumes, geometric errors and how deep the tiles go all come from the package,
so packages can stop at different levels (L10 in one, L15 in another).

Coverage can be wider than the packages: a dataset that covers part of a face
can list the whole face. For a package that isn't there, Porter serves a
stand-in: a tile for its cell with no children, drawing the base globe's tile
for the cell in terrain layers and nothing in others. A 404 there would hold
back more than the missing package: clients that refine by replacement, like
CesiumJS, draw a tile's children only once all of them have loaded, so the
package's loaded siblings would never be drawn. Stand-ins are cached for a
minute, like 404s, so a package added later is served soon.

Porter finds a package's tile for its cell by the `MAXAR_grid` extension on its
tiles, reading only the external tilesets on the way to it. A package whose
tiles don't name their cells is served with its own root tile.

Layers with `contentTransforms` build their content from the source, so Porter
builds their tiles down to `sourceS2ContentMaxLevel`, or a transform's
`tileLevel`.

A layer's root tileset (`/{id}`) carries what the layer's definition says of the
whole tileset: `tilesetRootProperty`, `tilesetMetadata` and `tilesetSchema`, as
a package's tileset does. Having the schema at the root gives clients it for
the metadata of the packages' tiles under it too. The root also declares
`MAXAR_grid` (`{ "type": "s2" }`). See [the tileset's structure](/api/3d-tiles#structure).

### Heights

The tiles Porter builds take their heights from a base globe: the layer's
`heightsLayer`'s `baseGlobeTerrainUri`, or the layer's own. Each cell gets the
heights of the base globe's tile for it, or of its deepest ancestor there, then:

- up to at least 100m, the most the sea surface gets above the ellipsoid. In the
  ocean, a base globe gives the sea floor, but packages hold the surface too.
- `heightsBelow` lower (500m by default), plus a tenth of the depth below sea
  level, since a base globe's sea floor is smoother than the packages'.
- `heightsAbove` higher (1000m by default), for buildings and for peaks the base
  globe smooths.

Tiles are seen from above, so the margin below costs little. The margin above
decides how near a tile seems: lower it to tighten the tiles of a layer whose
data stays near the ground. Measured against OWT terrain packages, the base
globe's heights were up to 25m short on land, 250m short in alpine valleys and
lakes, and 400m short on the deep sea floor, so tight margins can leave some
data outside its tile.

Like the packages' tiles, each tile Porter builds names its S2 cell in a
`MAXAR_grid` extension: `face`, `level`, `index` (`[col, row]`), and a
`boundingBox` of the cell's bounds in its face's ST coordinates and the
ground's heights there. Those are the base globe's heights without the margins,
for clients that want the ground's range rather than the tile's; a package's tiles
give the same heights in both.

A layer without a base globe, or whose `heightsLayer` can't be loaded (Porter
logs it at `warn`), has tiles from -9000m to 9000m. Changing where heights come
from changes the layer's hash, so clients fetch the new tiles.

## Templates and instances

Rather than a config per layer, a whole dataset of a product, like a Refined
STE 3D Terrain Pack 8.0, can be one instance file in the layer config folder.
It names a template, which knows every layer of the product: terrain, a vector
layer per feature type in the OWT data model (and navmesh; not the features the
data model marks internal), and model layers.
Where points reference their models (NGC, RVCT), Porter inlines the buildings',
bridge spans' and bridge piers' models into `Mdl` layers. Where the packs
inline them themselves (OWT-O), `Population.BuildingMdl` serves the packs'
`BuildingMdl.3tz`, and `extracted_veg` and `extracted_bridges` their models
extracted from the surface.

```json
{
    "template": "refined-ste-8.0-ngc",
    "sourceRoot": "s3://bucket/dataset/product_package_{CONTENT_ROOT_TOKEN}/vricon_ste_refined/",
    "coverageTokens": ["1", "3", "5", "7", "9", "b"],
    "baseGlobeTerrainUri": "s3://bucket/base_globe/terrain.3tz",
    "version": 0
}
```

Saved as `my-dataset.json`, it serves layers named after the archives in the
packs: `my-dataset.terrain`, `my-dataset.Population.BuildingPnt`,
`my-dataset.Navmesh.Navmesh64mSrf`, and `my-dataset.Population.BuildingMdl` for
the buildings as inlined models. Every layer is served, whether or not the
dataset has data for it. Vector layers take their heights from the instance's
terrain.

Each layer's root tileset has the metadata and schema its packages' tilesets
have (content type, F-codes, geometry types, data model version, and so on),
and each vector layer's features' properties schema is served where that
metadata's `propertiesSchemaUri` points, `{id}/{hash}/properties.schema.json`.
What only a package can say (its token, dates, ids, whether it has models) is
left out.

How models are served depends on how the packs hold them:

- Where points reference their models (`refined-ste-8.0-ngc`,
  `refined-ste-8.0-rvct`): a point layer whose features can place models
  (`OWT_MDL`) marks it, and their rotation (`AOO`), in its properties schema.
  The point layers of buildings, bridge spans and bridge piers also serve
  [model bundles](/api/3d-tiles#model-bundles) at level 14: `/layers` gives
  them `modelBundles`. Their models are served as model layers too, inlined
  by Porter (`Population.BuildingMdl`, `TransportationGround.BridgeSpanMdl`,
  `TransportationGround.BridgePierMdl`).
- Where the packs inline them (`refined-ste-8.0-owt-o`): points reference no
  models, so their properties schemas don't mark any, and no layer serves
  bundles. `Population.BuildingMdl` is the packs' own `BuildingMdl.3tz`,
  served as stored, like `extracted_veg` and `extracted_bridges`. There are
  no bridge model layers.

- `template`: The template's id.
- `sourceRoot`: The root of a pack, with `{CONTENT_ROOT_TOKEN}` for its package
  token, ending in `/`.
- `coverageTokens`, `baseGlobeTerrainUri` (optional), `version`: As in a layer
  definition, for every layer.
- `description`: Optional, put before each layer's description.
- `rootGeometricError`: Optional, every layer's `rootGeometricError`, for a
  dataset whose packs were built with other geometric errors than the
  template's. Give the packs' geometric error at level 0: a package's root
  tile's, times 2 to the package level. The bundled Refined templates have
  32768, as dapper has given every tileset since December 2026 (8 times the
  finest leaf imagery resolution at the leaf level); packs built before have
  131072. A layer's tiles Porter builds then meet its packages' own without
  the geometric error rising on the way down.
- `include`, `exclude`: Optional lists of layer names (`Population.BuildingPnt`)
  to serve only, or to leave out.
- `vectorTileProperties`: Optional, every vector layer's
  `vectorTileProperties`, e.g. `{ "exclude": ["UFI", "FUFI"] }` to leave the
  features' identifiers out of every layer's vector tiles. A layer's own in
  `layers` is used over it.
- `layers`: Optional fields to set on layers' definitions, by layer name, e.g.
  `{ "Population.BuildingPnt": { "heightsAbove": 300, "assetId": 5 } }`.

Each layer's `assetId` is a hash of its id, so it's stable and differs between
instances; set it in `layers` to keep one a client already uses. Porter logs
layers that share an asset id at `warn`.

Porter bundles templates for OWT Refined STE 3D Terrain Pack 8.0 datasets:
`refined-ste-8.0-ngc` (1.0m leaf data at S2 L12), `refined-ste-8.0-owt-o` and
`refined-ste-8.0-rvct` (0.5m leaf data at S2 L13). A template file in a
`templates/` folder under the layer config URI, named after its id
(`templates/refined-ste-8.0-ngc.json`), is used in place of the bundled one.
The Refined templates are generated from the OWT data model the packs were
built with by `make-refined-template`; see `templates/README.md` in Porter's
source.

`owt-o-3dsm` is for OWT-O 3D surface models: a package per S2 L7 cell, each
a `surface.3tz` of textured mesh, about 30m at L9 over water and 9m at L11
over land. Its one layer, `surface`, serves the packages' tiles from L7 down,
and the base globe's above, where a package's own tiles cover only its cell.

```json
{
    "template": "owt-o-3dsm",
    "sourceRoot": "s3://bucket/pilot_globe/{CONTENT_ROOT_TOKEN}/",
    "coverageTokens": ["1", "3", "5", "7", "9", "b"],
    "baseGlobeTerrainUri": "s3://bucket/cglobe/v0.3.0/terrain.3tz",
    "version": 0
}
```

The packages hold no rasters, so the layer has no imagery, elevation or land
cover tiles, and can't give vector layers their heights.

## Changing layer definitions

Layer definitions are loaded on-demand. They are cached in memory by Porter for
`--layer-definition-ttl` (5m by default). Changing an existing layer definition
means the change will not necessarily get picked up right away if it has
recently been used. This helps reduce the load on the config storage layer and
improve response times.

If a layer has never been accessed, or is a new layer entirely, it will be
picked up right away.

Instances are cached the same way, as are the templates they name: a change to
an instance or to a template in `templates/` reaches its layers once the
instance's cache entry expires. A template's layers change their hash when
their definitions do, so clients fetch new tiles.
