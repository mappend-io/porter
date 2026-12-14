# Usage

## Quick start

### Create a layer definition file

Porter needs at least one [layer definition](/guide/layer-definitions) to be useful. A layer definition describes where Porter can locate source content, what area it covers, etc.

For a dataset of OWT Refined terrain packs, one [instance](/guide/layer-definitions#templates-and-instances) of a bundled template can stand for all its layers instead: terrain, every vector layer, and models. Its layers are named `{file}.{layer}`, like `my-dataset.terrain`.

### Run Porter

```bash
porter --base-url http://localhost:3200 --layer-config-uri file:///some/path/to/layers/
```

### Use one of Porter's built-in previewers to inspect the layer

- Use the bundled CesiumJS viewer: http://localhost:3200/?layers=my-layer
- Or MapLibreGL JS: http://localhost:3200/terrarium_viewer/my-layer
- An instance's layers: http://localhost:3200/?layers=my-dataset.terrain,my-dataset.Population.BuildingMdl

### Use a 3D Tiles compatible tool to access the data

Point your own CesiumJS, Cesium Native or other 3D Tiles tooling to http://localhost:3200/my-layer.

### Programmatically discover available layers

Use `http://localhost:3200/layers` to discover all known layers and endpoints

## Command line reference

```text
Usage: porter [OPTIONS] --base-url <BASE_URL> --layer-config-uri <LAYER_CONFIG_URI>

Options:
      --log-level <LOG_LEVEL>
          Log level [env: RUST_LOG=] [default: porter=info]
      --pretty-log
          Use pretty logging instead of JSON [env: PRETTY_LOG=] [default: false]
      --listen-addr <LISTEN_ADDR>
          Listen address [env: LISTEN_ADDR=] [default: 0.0.0.0:3200]
      --base-url <BASE_URL>
          Public base url, under which every URL Porter hands out is built. May include a path prefix, e.g. https://example.com/porter [env: BASE_URL=]
      --cors-origin <CORS_ORIGIN>
          Allow CORS from a specific origin, or "*" for any [env: CORS_ORIGIN=]
      --metrics-listen-addr <METRICS_LISTEN_ADDR>
          Prometheus metrics listen address [env: METRICS_LISTEN_ADDR=]
      --cpus <CPUS>
          About how many CPU cores to use at once, for serving requests and for the work behind them (decoding, decompressing, building models). All of them if not given. Not a hard limit: use a container's CPU limit for one [env: PORTER_CPUS=]
      --layer-config-uri <LAYER_CONFIG_URI>
          Location of layer configuration JSON documents [env: LAYER_CONFIG_URI=]
      --layer-definition-ttl <LAYER_DEFINITION_TTL>
          How long should layer definitions stay in the cache? [env: LAYER_DEFINITION_TTL=] [default: 5m]
      --block-cache-size <BLOCK_CACHE_SIZE>
          Bound resource loader block cache [env: BLOCK_CACHE_SIZE=] [default: 2GiB]
      --entry-cache-size <ENTRY_CACHE_SIZE>
          Bound resource loader cache of compressed archive entries, used when reading many small entries at once, e.g. referenced models [env: ENTRY_CACHE_SIZE=] [default: 1GiB]
      --raster-source-cache-size <RASTER_SOURCE_CACHE_SIZE>
          Bound cache of decoded raster sources, shared by the imagery, elevation and class tiles cut from them [env: RASTER_SOURCE_CACHE_SIZE=] [default: 512MiB]
      --vector-source-cache-size <VECTOR_SOURCE_CACHE_SIZE>
          Bound cache of parsed vector source tiles (GeoJSON), which vector tiles are cut from [env: VECTOR_SOURCE_CACHE_SIZE=] [default: 512MiB]
      --vector-tile-cache-size <VECTOR_TILE_CACHE_SIZE>
          Bound cache of built vector tiles, read as ranges of PMTiles archives [env: VECTOR_TILE_CACHE_SIZE=] [default: 256MiB]
      --tls-cert <TLS_CERT>
          TLS certificate file path [env: TLS_CERT=]
      --tls-key <TLS_KEY>
          TLS private key file path [env: TLS_KEY=]
  -h, --help
          Print help
```

## URI notes

Both filesystem and S3 paths are supported, but in all cases full URIs must be
supplied. Raw filesystem paths are never allowed to be passed to
`--layer-config-uri` or in `sourceUriContentTemplate`.

Valid URIs:

- `file:///path/to/layers/` (note trailing slash indicates this is a directory)
- `s3://bucket/my-prefix/layers/` (note trailing slash)

Invalid URIs:

- `/path/to/layers/`
- `/path/to/layers` (technically valid, but won't do what is expected, add
  trailing `/`)

## Deploying with S3

Porter only reads from S3. It never writes, deletes or uploads.

### Credentials

Porter uses the AWS SDK's default credential and region chain: environment
variables (`AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_REGION`, ...),
shared config and credential files (`AWS_PROFILE`), a web identity token
(EKS IRSA), the ECS container credentials endpoint, or the EC2 instance
metadata service. Prefer a role (an instance profile, task role or service
account role) over static keys.

### Permissions

Porter needs two S3 actions:

- `s3:GetObject` on every object it reads: layer definitions, source content
  archives, rasters, the base globe, and the models that referenced-model
  layers point to.
- `s3:ListBucket` on every bucket it reads from. Porter lists the layer config
  URI to discover layers. On the content buckets, `s3:ListBucket` is what lets
  S3 tell Porter that an object doesn't exist.

Grant `s3:ListBucket` on the content buckets, even though Porter never lists
them. Without it, S3 answers a request for a missing object with
`403 Access Denied` instead of `404 Not Found`. Porter can't tell that apart
from a real failure, so every request for an area outside a layer's data
becomes a 502 instead of a 404 or an empty tile, and raster tiles that cover
the edge of the data fail entirely. See
[How it works](/guide/how-it-works#http-caching).

If a bucket uses SSE-KMS encryption, Porter also needs `kms:Decrypt` on its
key.

A minimal policy, with the layer definitions and content in separate buckets:

```json
{
  "Version": "2012-10-17",
  "Statement": [
    {
      "Effect": "Allow",
      "Action": "s3:ListBucket",
      "Resource": [
        "arn:aws:s3:::my-config-bucket",
        "arn:aws:s3:::my-content-bucket"
      ]
    },
    {
      "Effect": "Allow",
      "Action": "s3:GetObject",
      "Resource": [
        "arn:aws:s3:::my-config-bucket/*",
        "arn:aws:s3:::my-content-bucket/*"
      ]
    }
  ]
}
```

To limit Porter to prefixes, narrow the `s3:GetObject` resources (for example
`arn:aws:s3:::my-content-bucket/prefix/*`) and add an `s3:prefix` condition to
`s3:ListBucket`:

```json
"Condition": { "StringLike": { "s3:prefix": ["prefix/*"] } }
```

When you narrow access this way, include every location layers point to. A
layer's `sourceUriContentTemplate` and `baseGlobeTerrainUri` are in its
definition, but referenced-model layers also read the models named by each
point's `OWT_MDL`, which can be in another prefix or bucket.

### Custom certificate authorities

Porter verifies S3's TLS certificate against the system's trusted certificate
authorities, which in the container image are Debian's `ca-certificates`
bundle at `/etc/ssl/certs/ca-certificates.crt`. It doesn't fall back to any
certificates of its own. If S3 is reached through a TLS-inspecting proxy, or
is an S3-compatible store with a private CA, Porter needs to trust that CA.

By default, Porter loads the bundle file and every PEM file in
`/etc/ssl/certs`. To trust your CA alongside the public ones, mount its PEM
file into `/etc/ssl/certs`. No environment variable is needed.

To choose the trusted certificate authorities yourself, set either of these:

```bash
SSL_CERT_FILE=/etc/porter/ca-bundle.pem
# Or directories of PEM files, separated by `:`
SSL_CERT_DIR=/etc/porter/certs
```

Setting either one replaces the default locations rather than adding to them,
and Porter loads every file in each directory. Pointing `SSL_CERT_DIR` at
`/etc/ssl/certs` therefore still trusts the public bundle there. Include every
CA that Porter's S3 and credential endpoints (STS, for example) chain to.

Porter loads the certificates once per process, so restart it after changing
them.

### Checking access

Before pointing Porter at a bucket, you can check the role's access with the
AWS CLI:

```bash
# Listing works: Porter can discover layers
aws s3 ls s3://my-config-bucket/prefix/layers/
# A missing key reports 404 (Not Found), not 403 (Forbidden)
aws s3api head-object --bucket my-content-bucket --key prefix/no-such-key
```

A layer definition that Porter can't read or parse is left out of `/layers`,
and Porter logs `Skipping layer <id>: ...` at `warn` with the cause, such as
an access error or an option this version doesn't support. The layer's own
endpoints return 404.

## Configuration

The options named in the usage section above may be specified on the command
line, the environment or a `.env` file from the current working directory.

The syntax for a `.env` file consists of key-value pairs. For example:

```text
LISTEN_ADDR=0.0.0.0:3200
LAYER_CONFIG_URI=file:///path/to/layers/
# Or, if using S3:
#LAYER_CONFIG_URI=s3://my-bucket/prefix/layers/
METRICS_LISTEN_ADDR=0.0.0.0:9000
```

Note that while options may be provided several ways, the precedence is
(highest-first):

- Explicit command line options
- Environment variables
- `.env` variables

## CPU use

Porter uses every CPU core available to it when it has the work: a thread per
core serves requests, and the CPU-heavy work behind them (decoding rasters,
decompressing archive entries, parsing and building models) runs on as many
cores at once.

`--cpus` (or `PORTER_CPUS`) sets about how many cores it uses instead, e.g.
to share a machine: that many threads serve requests, and no more than that
many CPU-heavy jobs run at once, the rest waiting their turn. Requests aren't
refused, only slower under load. Reads from files and S3 aren't counted, so it
is a target rather than a hard limit: building model tiles from warm caches
kept 2.1 cores busy with `--cpus 2`, 4.4 with `--cpus 4`, and 22 of 32
without it. For a hard limit, give the container one (`docker run --cpus`, a
Kubernetes CPU limit); Porter then sizes itself to that.

## Bundled CesiumJS viewer

Porter includes a bundled CesiumJS environment. Pass query parameters in the
URL to load one or more layers:

```text
http://localhost:3200/?layers=my-layer,my-other-layer
```

NOTE: When a base globe is supplied in a layer configuration to supply backfill,
add a query parameter to the viewer URL `noglobe` to prevent the default imagery
from interfering.

```text
http://localhost:3200/?layers=my-layer,my-other-layer&noglobe
```

Add `lulc` to show land cover instead of imagery on terrain whose glTF carries
it, as an `EXT_mesh_features` feature ID texture with a `color` property per
class (like OWT terrain's `owt_lulc`). It uses CesiumJS styling, with colors
from each tile's own property table:

```text
http://localhost:3200/?layers=my-layer&noglobe&lulc
```

The same in your own CesiumJS. Without HDR, CesiumJS treats style colors as
linear (as of 1.148), so convert the table's sRGB colors or they come out
lighter:

```js
const linear = (i) => `pow(\${color}[${i}] / 255.0, 2.2) * 255.0`;
tileset.style = new Cesium.Cesium3DTileStyle({
    color: `rgb(${linear(0)}, ${linear(1)}, ${linear(2)})`,
});
tileset.colorBlendMode = Cesium.Cesium3DTileColorBlendMode.REPLACE;
```

CesiumJS downloads the land cover texture of each terrain tile whether or not
it's shown.

Add `wireframe` to draw each layer's triangles as lines over it, from a second
copy of the tileset. The bundled CesiumJS is patched so this works with 32-bit
indices on meshes that would fit 16-bit ones; CesiumJS otherwise reads such
indices back as 16-bit (as of 1.148).

The Globe, Land cover and Wireframe checkboxes switch `noglobe`, `lulc` and
`wireframe` without reloading, and keep the URL up to date.

## Bundled MaplibreGL JS viewer for Mapzen Terrarium/WMTS imagery tiles

Porter includes a bundled MaplibreGL environment. Elevation and imagery data may be
previewed using the URL format:

```text
http://localhost:3200/terrarium_viewer/my-layer
```

The layer's class rasters, if any, are offered as base layers alongside imagery,
selected by name or with `baseLayer=<name>` in the URL. Classes without a color
show the background.

The Features list draws a vector layer over the map, from its [vector
tiles](/api/vector-tiles): `featureLayer=<layer id>` in the URL. Features show
from the layer's lowest vector tile zoom (12 by default), and the panel says
so when the view is farther out. Click a feature for its properties.

The Overlays row lists the [overlays](/api/overlays) Porter has, if any, and
draws those switched on over everything else: `overlays=<overlay id>` in the
URL, with commas between several. Where an overlay has languages, the list
beside them sets the language of the names: `overlayLanguage=<language>`.
The default is English where an overlay has `en`.

The map is `porterMap` in the browser's console.
