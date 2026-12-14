# Overlays

An overlay is lines and names from vector files, such as the borders, states,
cities and country names of [Natural Earth](https://www.naturalearthdata.com/),
drawn as transparent PNG tiles to lay over imagery. Names can be asked for in
any language the files have them in.

```
GET /overlay/{overlay_id}/{hash}/{z}/{x}/{y}.png
GET /overlay/{overlay_id}/{hash}/{language}/{z}/{x}/{y}.png
```

`/layers` gives `…/overlay/{overlay_id}/{hash}`, with the overlay's current
hash, as its `overlay_wmts_simple_png` endpoint, and one more for each of its
languages, named for the language. Tiles are XYZ tiles in Web Mercator, with
`y` counted from the north, at zooms 0 to 22. `{y}@2x.png` is the same tile
with twice the pixels.

Tiles are drawn when they are asked for, from files Porter reads once and
keeps in memory. Nothing is built ahead of time.

## Response

`200 OK` · `image/png`

A 256 by 256 pixel image with an alpha channel, or 512 by 512 for `@2x`, for
screens with that many pixels.

| Request | Response |
| --- | --- |
| A tile with nothing in it | `200`, and a fully transparent tile. |
| A tile outside its zoom, a zoom past 22, or anything but `.png` | `404` |
| An overlay that isn't there, or a language it doesn't list | `404` |
| A source file or font that can't be read | `502`, not cached. It is logged at `warn`. |

## Defining an overlay

An overlay is a file in the layer config folder, beside the layer
definitions, with `overlay` in it. Its name is the overlay's id:
`countries.json` is served under `/overlay/countries/`.

```json
{
  "description": "Country borders and names",
  "overlay": [
    { "source": "s3://my-bucket/ne/ne_10m_coastline.fgb", "line": { "width": 0.75 } },
    { "source": "s3://my-bucket/ne/ne_10m_admin_0_boundary_lines_land.fgb", "line": {} },
    { "source": "s3://my-bucket/ne/ne_10m_admin_0_countries.fgb", "label": { "text": "NAME" } }
  ]
}
```

That is the whole config for white coastlines, borders and country names.
With states, cities, and names in Chinese:

```json
{
  "description": "Borders and names",
  "languages": {
    "en": {},
    "zh": { "font": "s3://my-bucket/fonts/NotoSansCJKsc-Medium.otf" },
    "zht": { "font": "s3://my-bucket/fonts/NotoSansCJKtc-Medium.otf" },
    "fr": {}
  },
  "overlay": [
    { "source": "s3://my-bucket/ne/ne_10m_coastline.fgb", "line": { "width": 0.75 } },
    {
      "source": "s3://my-bucket/ne/ne_10m_admin_1_states_provinces_lines.fgb",
      "line": { "width": 0.6, "color": "#ffffffcc", "casingWidth": 0.5, "dash": [3, 2] }
    },
    { "source": "s3://my-bucket/ne/ne_10m_admin_0_boundary_lines_land.fgb", "line": {} },
    {
      "source": "s3://my-bucket/ne/ne_10m_admin_0_countries.fgb",
      "label": { "text": "NAME", "size": 13.5 }
    },
    {
      "source": "s3://my-bucket/ne/ne_10m_populated_places.fgb",
      "label": { "text": "NAME", "size": 11, "rank": "SCALERANK", "marker": {} }
    },
    {
      "source": "s3://my-bucket/ne/ne_10m_admin_1_states_provinces.fgb",
      "label": { "text": "name", "size": 10, "uppercase": true, "letterSpacing": 0.08, "color": "#ffffffd9" }
    }
  ]
}
```

Lines are drawn in the order of their sources, the last on top. Names are
drawn over all the lines, and placed in the order of their sources too: here
a country's name keeps its place before a city's, and a city's before a
state's.

| Field | Type | Description |
| --- | --- | --- |
| `overlay` | `Source[]` | What is drawn. At least one. |
| `description` | `string?` | Shown in `/layers`. |
| `languages` | `object?` | The languages names can be asked for in, each with the font its letters need, if any. See [Languages](#languages). |
| `font` | `string?` | A TrueType or OpenType font file to draw names with instead of the bundled Noto Sans Medium, as a `file:` or `s3:` URI. |
| `version` | `number?` | Any number. Change it when a source file changes: see [Caching](#caching). |

### Source

| Field | Type | Description |
| --- | --- | --- |
| `source` | `string` | A GeoJSON or FlatGeobuf file, as a `file:` or `s3:` URI. See [Source files](#source-files). |
| `line` | `Line?` | Draws the source's lines, and the outlines of its polygons. `{}` for the defaults. |
| `label` | `Label?` | Names the source's features. A source needs `line`, `label` or both. |
| `filter` | `object?` | Only the features that have one of the listed values for each property: `{ "FEATURECLA": ["International boundary (verify)", "Disputed (please verify)"] }`. |
| `minZoom`, `maxZoom` | `number?` | The tile zooms the source is drawn at. All of them, if left out. |

### Line

| Field | Default | Description |
| --- | --- | --- |
| `color` | `#ffffff` | `#rrggbb` or `#rrggbbaa`. |
| `width` | `1.25` | Pixels. |
| `casingColor` | `#00000059` | A second, wider line under the first, so that a white line shows over snow and sand as well as over sea. |
| `casingWidth` | `0.75` | Pixels of casing either side of the line. `0` for none. |
| `dash` | none | Pixels drawn and pixels left out, in turn: `[4, 3]`. |
| `minZoom` | `MIN_ZOOM` | The property with the tile zoom a feature is drawn from. Natural Earth gives the states of large countries 2, and the smallest provinces 11. |

### Label

| Field | Default | Description |
| --- | --- | --- |
| `text` | required | The property with the name: `NAME`. Features without it aren't named. |
| `size` | `12.5` | Pixels. |
| `color` | `#ffffff` | |
| `haloColor` | `#000000b3` | Drawn around the letters, to set them off from what is under them. |
| `haloWidth` | `1.4` | Pixels. `0` for none. |
| `uppercase` | `false` | |
| `letterSpacing` | `0` | Space added between letters, as a fraction of `size`. |
| `wrap` | `9` | A name wider than this many times `size` goes on more lines, broken between words, or anywhere in Chinese, Japanese and Korean. |
| `marker` | none | A dot where the feature is, with its name beside it: `{}` for a white dot of `radius` 2.5 with a dark edge, or its `radius`, `color`, `casingColor` and `casingWidth`. For cities. |
| `rank` | `LABELRANK` | The property that ranks a source's names, lowest first: where two would overlap, the one that ranks first is shown. |
| `minZoom`, `maxZoom` | `MIN_LABEL` or `MIN_ZOOM`, `MAX_LABEL` | The properties with the tile zooms a name shows from and to. |
| `lon`, `lat` | `LABEL_X` or `LONGITUDE`, `LABEL_Y` or `LATITUDE` | The properties with where a name goes, in degrees. |

The defaults of the last three rows, and of a line's `minZoom`, are the
properties Natural Earth's files have, so those files need none of them set.
Properties are found however a file cases them, as Natural Earth writes both
`MIN_LABEL` (for countries) and `min_label` (for states).

A file without them still works: its names rank alike, show at every zoom,
and go in the middle of a polygon's largest part, the middle of a line, or on
a point. To switch one off for a file that has it, name a property the file
doesn't have: `"maxZoom": "none"` keeps country names at every zoom.

## Telling borders apart

Maps rank boundaries by weight first and by pattern second: a country's
border is the heaviest line and unbroken, a state's is half the weight and
broken into short dashes, and a border that is disputed keeps a country's
weight but is dashed. Names follow the same order: countries largest, states
in small spaced capitals, cities beside a dot.

A source's `filter` picks the lines of one rank, and a file can be listed
more than once to draw each rank its own way. It is still read once. With
Natural Earth's classes:

```json
{ "source": "s3://my-bucket/ne/ne_10m_admin_1_states_provinces_lines.fgb",
  "filter": { "FEATURECLA": ["Admin-1 boundary"] },
  "line": { "width": 0.6, "color": "#ffffffb3", "casingWidth": 0.4, "dash": [2, 2] } },
{ "source": "s3://my-bucket/ne/ne_10m_admin_1_states_provinces_lines.fgb",
  "filter": { "FEATURECLA": ["Admin-1 region boundary"] },
  "line": { "width": 0.8, "color": "#ffffffd9", "casingWidth": 0.5, "dash": [5, 2] } },
{ "source": "s3://my-bucket/ne/ne_10m_admin_0_boundary_lines_land.fgb",
  "filter": { "FEATURECLA": ["Disputed (please verify)", "Indefinite (please verify)",
    "Line of control (please verify)", "Indeterminant frontier"] },
  "line": { "width": 1.5, "dash": [7, 4] } },
{ "source": "s3://my-bucket/ne/ne_10m_admin_0_boundary_lines_land.fgb",
  "filter": { "FEATURECLA": ["International boundary (verify)"] },
  "line": { "width": 1.5 } }
```

Natural Earth's state lines cover every country, as each divides itself:
states, provinces, departments, counties. `Admin-1 boundary` is those
divisions, and `Admin-1 region boundary` the larger regions some countries
group them into, like France's regions over its departments. The other
classes (`Admin-1 statistical boundary`, `Admin-1 statistical meta bounds`)
are groupings for statistics that no government draws, and the filters above
leave them out. Each line has the zoom it is drawn from: the states of the
USA, Canada and Australia from 2, those of Brazil, Russia, India and China by
4, most countries' at 6 to 8, and the small divisions of countries like the
United Kingdom and Slovenia from 10.

## Languages

`languages` lists the languages an overlay's names can be asked for in. The
name of each is the end of the properties that hold its names: with
`"text": "NAME"`, language `zht` reads `NAME_ZHT`, or `name_zht`. Natural
Earth has `ar`, `bn`, `de`, `el`, `en`, `es`, `fa`, `fr`, `he`, `hi`, `hu`,
`id`, `it`, `ja`, `ko`, `nl`, `pl`, `pt`, `ru`, `sv`, `tr`, `uk`, `ur`, `vi`,
`zh` (simplified Chinese) and `zht` (traditional, as written in Taiwan) for
its countries, states and cities.

A tile under `/overlay/{id}/{hash}/zht/` has the same lines and the same
places named as one without a language. A feature with no name in the
language keeps the name it has in `text`.

Natural Earth's own name fields are partly local names: Bayern and Nürnberg
rather than Bavaria and Nuremberg, for 1,265 of its 4,596 states and 950 of
its 7,342 cities. List `en` for names in English, which its `NAME_EN` fields
have. The bundled viewer shows `en` by default where an overlay has it.

The bundled font has Latin, Greek and Cyrillic letters. A language written
in others needs a `font` of its own:

```json
"languages": {
  "zht": { "font": "s3://my-bucket/fonts/NotoSansCJKtc-Medium.otf" },
  "ar": { "font": "s3://my-bucket/fonts/NotoSansArabic-Medium.ttf" },
  "ru": {}
}
```

Each letter is drawn with the first font that has it: the overlay's (or the
bundled one), then the language's. A name with a letter none of them has is
shown as `text` has it, and Porter logs how many at `warn`. One that can't
be written as `text` has it either is left out, and logged too.

For Chinese, use the full [Noto Sans CJK](https://github.com/notofonts/noto-cjk)
files (`Sans/OTF/TraditionalChinese/NotoSansCJKtc-Medium.otf`, 16MB) and not
the region subsets: the Taiwan subset lacks a letter of 700 of Natural
Earth's 12,000 traditional Chinese city and state names. Arabic is set right
to left, with its letters joined. A font that comes in every weight is used
at medium.

## Source files

A source is a GeoJSON feature collection or a
[FlatGeobuf](https://flatgeobuf.org/) file, in longitude and latitude
(EPSG:4326). Porter tells the two apart by their first bytes, not by their
names. A FlatGeobuf file in another coordinate system is refused, by what it
says it is in or by coordinates that can't be degrees.

Natural Earth publishes GeoJSON in its
[repository](https://github.com/nvkelso/natural-earth-vector/tree/master/geojson),
and Porter reads those as they are. GDAL converts them, shapefiles and most
other formats to FlatGeobuf, which is read two to three times as fast:

```sh
ogr2ogr -f FlatGeobuf -where "OGR_GEOMETRY IS NOT NULL" \
    ne_10m_admin_1_states_provinces_lines.fgb ne_10m_admin_1_states_provinces_lines.geojson
```

The `-where` leaves out features without a geometry, which a FlatGeobuf file
can't hold. Natural Earth's state lines have one.

A source is read whole the first time a tile at one of its zooms needs it,
and kept parsed, with only the properties the overlay reads. Of a source that
is only named, only the point each name goes at is kept. That suits files of
up to a few tens of megabytes: Natural Earth's 1:10m states are 41MB of
GeoJSON, read in 115ms, or 26MB of FlatGeobuf, read in 50ms. The features of
a layer's packages can't be an overlay's source: for those, see [Vector
tiles](/api/vector-tiles). A source that takes more than 512MiB parsed isn't
kept, and is read again for every tile: Porter says so at `warn`.

Natural Earth's 1:10m lines are drawn for maps of a country or a region,
and sit up to a few hundred metres from where the coast or border is in
imagery when zoomed in close. A source's `maxZoom` stops it short of that,
at the cost of the lines going away as you zoom in.

Which borders are drawn is up to the data. Natural Earth draws borders as
they are held on the ground, and publishes variants as particular countries
see them.

## How names are placed

Which names show, and where, is decided once for the whole world at each
zoom, not tile by tile:

- Names are placed source by source, in the order the overlay lists them,
  and within a source in order of `rank`, then by name. A name that would
  come within 4 pixels of one already placed is left out at that zoom.
- A name with a `marker` goes to the right of it, or to its left, above or
  below, whichever has room first. Without room for the name, or for the
  marker, neither is drawn.
- A name that reaches into several tiles is drawn in each, and the pieces
  meet. So does a name across the antimeridian.
- A name shows at the tile zooms its `minZoom` and `maxZoom` properties give.
  Natural Earth names large countries at zooms 2 to 6 or so, the largest
  states from 4, and most cities from 6 or 7.
- Names stay the same size at every zoom, one per feature, and level. They
  don't follow lines.

MapLibre GL JS shows 256 pixel tiles of zoom *z* at its own zooms *z* − 1.5 to
*z* − 0.5, so a name with `MIN_LABEL` 5 appears there from zoom 3.5.

## Using it

In MapLibre GL JS:

```js
const layers = await (await fetch("http://localhost:3200/layers")).json();
const overlay = layers.items.find((layer) => layer.id === "countries");
const endpoints = overlay.endpoints.filter((e) => e.type === "overlay_wmts_simple_png");
// The one without a name has names as the sources have them
const endpoint = endpoints.find((e) => e.name === "zht") ?? endpoints.find((e) => !e.name);
const sharp = window.devicePixelRatio > 1 ? "@2x" : "";

map.addSource("countries", {
    type: "raster",
    tiles: [`${endpoint.uri}/{z}/{x}/{y}${sharp}.png`],
    tileSize: 256,
    maxzoom: 22,
});
map.addLayer({ id: "countries", type: "raster", source: "countries" });
// With terrain on: one zoom of tiles across the screen
map.setSourceTileLodParams(1, 3, "countries");
```

With terrain enabled, MapLibre takes the tiles farthest from the camera from
a lower zoom, at the edges of a wide screen even when looking straight down.
Imagery only loses detail there, but names drawn into those tiles show at
twice the size. `setSourceTileLodParams(1, 3, source)` holds the overlay to
one zoom across the screen, pitched or not, as the bundled viewer does.

Between whole zooms MapLibre shows raster tiles of the nearest zoom shrunk
or enlarged to fit, from 71% to 141% of their size, and names with them: an
11 pixel city name can show at 8 pixels. A `tileSize` of `304` (256 × 2^¼)
makes it take a zoom further out a quarter zoom sooner, so names show at 84%
to 168% of their size, and `@2x` tiles keep them sharp when enlarged, on any
screen. The bundled viewer does both.

Any client that takes XYZ tile URLs reads it the same way. The bundled
[MapLibre viewer](/guide/usage) lists overlays in its Overlays row, with
their languages.

## What a tile costs

Measured with the second config above, per tile not yet in the cache:

| Zoom | 256 pixels | `@2x` |
| --- | --- | --- |
| 2 | 6ms, 26KB | 19ms, 57KB |
| 4 | 8ms, 30KB | 14ms, 69KB |
| 6 | 4ms, 25KB | 7ms, 54KB |
| 8 | 2ms, 12KB | 4ms, 27KB |
| 10 and closer | under 1ms, 4KB or less | 2ms, 9KB or less |

The first tile of an overlay also reads its sources and lays out their
names: 150ms for these six files as FlatGeobuf from local disk, 200ms as
GeoJSON. The first tile in another language, or at the other size, lays the
names out again: 90ms for these 12,000. Drawn tiles are kept, up to 64MiB of
them, and parsed sources up to 512MiB.

## Caching

The URL has the overlay's hash in it, so tiles are sent with
`Cache-Control: public, max-age=31536000, immutable`. The hash changes with
anything in the overlay's config, and with a Porter release that draws tiles
differently. `/layers` has the current URL, and is cached for 24 seconds. The
hash in a request isn't checked: a tile asked for under an old hash is drawn
from the current config.

Porter doesn't watch source files or fonts. After replacing one, change the
overlay's `version`: Porter then reads the files again, and clients fetch
new tiles.
