# Discover layers

Discover available layers and their respective endpoints.

```
GET /layers
```

## Response

`200 OK` · `application/json`

| Field | Type | Description |
| --- | --- | --- |
| `items` | `Layer[]` | All layers available. May be empty. Layers whose definitions fail to load are left out and logged at `warn`. |

### Layer

| Field | Type | Description |
| --- | --- | --- |
| `id` | `string` | Stable identifier. |
| `description` | `string?` | Friendly description. Optional. |
| `sourceLayer` | `string?` | The source layer the packages hold, as `Group/Layer`, e.g. `Navmesh/Navmesh64mSrf`: the archive's path under the packages' `vectors/` folder in `sourceUriContentTemplate`, without `.3tz`. Left out for other layers, like terrain. |
| `contentType` | `string` | `VECTOR` for GeoJSON layers, `MESH` for glTF layers (terrain, and models combined from points), as packages' `content_type` says. |
| `instance` | `string?` | The instance of a template the layer is from (see [Templates and instances](/guide/layer-definitions#templates-and-instances)). Left out for layers with a config of their own. |
| `modelBundles` | `object?` | For layers whose points place models: `{ "level": 14 }`. Every model the points in a cell at that level place is served as one bundle; see [Model bundles](/api/3d-tiles#model-bundles). |
| `endpoints` | `Endpoint[]` | User-consumable entry points. At least one. |

### Endpoint

| Field | Type | Description |
| --- | --- | --- |
| `type` | `string` | See [Endpoint types](#endpoint-types). |
| `uri` | `string` | Absolute URL. |

### Endpoint types

| Identifier | Description |
| --- | --- |
| `3d_tiles` | See [3D Tiles](/api/3d-tiles) |
| `ogc_api_features` | See [OGC API - Features](/api/ogc-api-features) |
| `imagery_wmts_simple_jpg` | See [WMTS Simple Imagery](/api/wmts-simple-imagery) |
| `elevation_mapzen_terrarium_rgb_png` | See [Mapzen Terrarium Elevation](/api/mapzen-terrarium-elevation) |

## Example

::: info Sample response
```json
{
  "items": [
    {
      "id": "terrain",
      "description": "An example terrain layer",
      "endpoints": [
        {
          "type": "3d_tiles",
          "uri": "http://localhost:3200/terrain"
        },
        {
          "type": "elevation_mapzen_terrarium_rgb_png",
          "uri": "http://localhost:3200/terrarium/terrain"
        },
        {
          "type": "imagery_wmts_simple_jpg",
          "uri": "http://localhost:3200/wmts/terrain"
        }
      ]
    },
    {
      "id": "building_footprints",
      "description": "An example feature layer",
      "endpoints": [
        {
          "type": "3d_tiles",
          "uri": "http://localhost:3200/building_footprints"
        },
        {
          "type": "ogc_api_features",
          "uri": "http://localhost:3200/features/collections/building_footprints/items"
        }
      ]
    }
  ]
}
```
:::
