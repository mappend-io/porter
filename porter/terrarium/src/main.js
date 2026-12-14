import "./style.css";
import * as maplibregl from "maplibre-gl";
// MapLibre starts its worker from a file: one of the viewer's own, for the CSP
import maplibreWorkerUrl from "maplibre-gl/dist/maplibre-gl-worker.mjs?url";
import "maplibre-gl/dist/maplibre-gl.css";
import { PMTiles, Protocol } from "pmtiles";
import S2Grid from "vgrid-maplibre/S2/S2Grid";

const id = globalThis.location.pathname.split("/").filter(Boolean)[1];
const TILE_URL = `/terrarium/${id}/{z}/{x}/{y}.png`;
const IMAGERY_URL = `/wmts/${id}/{z}/{x}/{y}.jpg`;

function getInitialView() {
    const params = new URLSearchParams(globalThis.location.search);
    return {
        lon: Number.parseFloat(params.get("lon")) || 120.6063,
        lat: Number.parseFloat(params.get("lat")) || 24.0493,
        zoom: Number.parseFloat(params.get("zoom")) || 12,
        pitch: Number.parseFloat(params.get("pitch")) || 0,
        bearing: Number.parseFloat(params.get("bearing")) || 0,
        featureLayer: params.get("featureLayer") || "none",
        baseLayer: params.get("baseLayer") || "imagery",
        hillshade: params.has("hillshade") ? params.get("hillshade") === "true" : true,
        grid: params.get("grid") === "true",
        overlays: (params.get("overlays") || "").split(",").filter(Boolean),
        overlayLanguage: params.get("overlayLanguage") || "",
    };
}

// How see-through polygons are filled, and their outlines from afar and
// close up: from afar an outline is as faint as the fill, where a tile holds
// tens of thousands of polygons a pixel or two across
const FILL_ALPHA = 0.4;
const OUTLINE_ALPHA_FAR = 0.4;
const OUTLINE_ALPHA_NEAR = 0.9;
// From this zoom polygons get a wider outline, as a line layer. That layer
// is most of what a dense tile costs to prepare (two thirds of a navmesh
// tile's time), so tiles from farther out are left without it.
const WIDE_OUTLINE_ZOOM = 14;

// Lines and points by zoom: hairlines, half see-through, from afar, growing
// to full weight close up. Each zoom in doubles the scale, so widths grow by
// a constant factor a zoom (exponential), as map styles draw roads.
const byZoom = (base, ...stops) => ["interpolate", ["exponential", base], ["zoom"], ...stops];
const LINE_WIDTH = byZoom(1.5, 8, 0.3, 11, 0.5, 13, 1, 15, 2, 17, 3.5, 19, 6);
const LINE_OPACITY = byZoom(1, 8, 0.35, 11, 0.5, 13, 0.85, 14, 1);
const POINT_RADIUS = byZoom(1.5, 8, 1.5, 12, 2.5, 14, 4, 18, 7);
const POINT_STROKE = byZoom(1, 10, 0, 13, 1);
const FILL_OPACITY = byZoom(1, 8, 0.6, 12, 1);

// Navmesh terrain types' colors, by TERRAIN_TYPE. This should be moved into
// layer definitions and exposed instead!
const TERRAIN_COLORS = [
    0, "transparent", // None
    1, "#a3e4d7",     // Land
    2, "#c3b091",     // Hill
    3, "#808b96",     // Mountain
    4, "#3498db",     // Water
    5, "#e67e22",     // Urban
    6, "#34495e",     // Road
    7, "#2980b9",     // Ocean
    8, "#7fb3d5",     // Bathymetry littoral
    9, "#5499c7",     // Bathy ocean
    10, "#154360",    // Bathy deep ocean
    11, "#1a5276",    // Ocean shipping lanes
    12, "#229954",    // Forest
    13, "#5d6d7e",    // Impassable mountains
    14, "#82e0aa",    // Terrain tree cover sparse
    15, "#196f3d",    // Dense
    16, "#f5b041",    // Suburban
    17, "#d35400",    // Downtown
    18, "#f1c40f",    // Cropland
    19, "#b9770e",    // Shrubland
    20, "#d98880",    // Bare
    21, "#ffffff",    // Snow ice
    22, "#5dade2",    // Water coastal
    23, "#2e86c1",    // Water shallow
    24, "#1b4f72",    // Water deep
    25, "#17a589",    // Marsh
    26, "#717d7e",    // Steep rugged
    27, "#424949",    // Extreme
    28, "#a93226",    // Road interstate
    29, "#c0392b",    // Road highway
    30, "#7f8c8d",    // Road minor
    31, "#85c1e9",    // Inland water
    32, "#117864",    // Swamp
];

// `#rrggbb` as that color, that see-through
function withAlpha(color, alpha) {
    if (!color.startsWith("#")) return color;
    const rgb = Number.parseInt(color.slice(1), 16);
    return `rgba(${rgb >> 16}, ${(rgb >> 8) & 255}, ${rgb & 255}, ${alpha})`;
}

function updateFeatureStyle() {
    if (!map.getLayer("features-poly") || currentFeatureLayer === "none") return;

    // Generate a deterministic hash from the layer name
    let hash = 0;
    for (let i = 0; i < currentFeatureLayer.length; i++) {
        hash = currentFeatureLayer.codePointAt(i) + ((hash << 5) - hash);
    }

    // Use the hash to pick a nice hue (0-360) and keep saturation/lightness pleasing
    const hue = Math.abs(hash % 360);
    // Navmesh by terrain type, anything else in its layer's color
    const byTerrainType = currentFeatureLayer.toLowerCase().includes("navmesh");
    const color = (alpha) => {
        const layerColor = `hsla(${hue}, 75%, 45%, ${alpha})`;
        if (!byTerrainType) return layerColor;
        const colors = TERRAIN_COLORS.map((entry) =>
            typeof entry === "string" ? withAlpha(entry, alpha) : entry,
        );
        return ["match", ["get", "TERRAIN_TYPE"], ...colors, layerColor];
    };

    map.setPaintProperty("features-poly", "fill-color", color(FILL_ALPHA));
    map.setPaintProperty("features-poly", "fill-outline-color", [
        "interpolate", ["linear"], ["zoom"],
        WIDE_OUTLINE_ZOOM - 2, color(OUTLINE_ALPHA_FAR),
        WIDE_OUTLINE_ZOOM, color(OUTLINE_ALPHA_NEAR),
    ]);
    map.setPaintProperty("features-outline", "line-color", color(1));
    map.setPaintProperty("features-line", "line-color", color(1));
    map.setPaintProperty("features-point", "circle-color", color(1));
}

function updateURL() {
    const center = map.getCenter();
    const zoom = map.getZoom();
    const params = new URLSearchParams(globalThis.location.search);
    params.set("lon", center.lng.toFixed(5));
    params.set("lat", center.lat.toFixed(5));
    params.set("zoom", zoom.toFixed(2));
    const pitch = map.getPitch();
    const bearing = map.getBearing();
    // Only include these if they aren't defaults, keeps normal top-down urls clean
    if (pitch > 0.5) {
        params.set("pitch", pitch.toFixed(1));
    } else {
        params.delete("pitch");
    }
    if (Math.abs(bearing) > 0.5) {
        params.set("bearing", bearing.toFixed(1));
    } else {
        params.delete("bearing");
    }
    if (currentFeatureLayer === "none") {
        params.delete("featureLayer");
    } else {
        params.set("featureLayer", currentFeatureLayer);
    }
    if (currentBaseLayer === "imagery") {
        params.delete("baseLayer");
    } else {
        params.set("baseLayer", currentBaseLayer);
    }
    if (hillshadeVisible) {
        params.delete("hillshade");
    } else {
        params.set("hillshade", "false");
    }
    if (gridVisible) {
        params.set("grid", "true");
    } else {
        params.delete("grid");
    }
    if (shownOverlays.size) {
        params.set("overlays", [...shownOverlays].join(","));
    } else {
        params.delete("overlays");
    }
    if (overlayLanguage) {
        params.set("overlayLanguage", overlayLanguage);
    } else {
        params.delete("overlayLanguage");
    }
    globalThis.history.replaceState(
        null,
        "",
        `${globalThis.location.pathname}?${params}`,
    );
}

const initial = getInitialView();
let currentFeatureLayer = initial.featureLayer;
// The layer's features, as OGC API Features items, and as vector tiles in a
// PMTiles archive where Porter serves one: then the tiles are drawn
let currentFeatureUrl = null;
let currentFeatureTilesUrl = null;
// Below this zoom the feature layer has nothing to draw
let featureMinZoom = null;
let currentBaseLayer = initial.baseLayer;
let hillshadeVisible = initial.hillshade;
let gridVisible = initial.grid;
// The overlays (names and lines drawn by Porter, as tiles) that are shown
const shownOverlays = new Set(initial.overlays);
// The language their names are in, of those an overlay has: none for the
// names as its sources have them
let overlayLanguage = initial.overlayLanguage;

maplibregl.setWorkerUrl(maplibreWorkerUrl);

// Vector sources at pmtiles:// URLs read their tiles as byte ranges of an archive
const pmtilesProtocol = new Protocol();
maplibregl.addProtocol("pmtiles", pmtilesProtocol.tile);

const map = new maplibregl.Map({
    container: "map",
    aroundCenter: false,
    style: {
        version: 8,
        sources: {
            osm: {
                type: "raster",
                tiles: ["https://a.tile.openstreetmap.org/{z}/{x}/{y}.png"],
                tileSize: 256,
                attribution: "&copy; OpenStreetMap Contributors",
                maxzoom: 19,
            },
            imagery: {
                type: "raster",
                tiles: [IMAGERY_URL],
                tileSize: 256,
                maxzoom: 16,
            },
            hillshadeDem: {
                type: "raster-dem",
                tiles: [TILE_URL],
                tileSize: 256,
                encoding: "terrarium",
                maxzoom: 16,
            },
            terrainDem: {
                type: "raster-dem",
                tiles: [TILE_URL],
                tileSize: 256,
                encoding: "terrarium",
                maxzoom: 16,
            },
        },
        layers: [
            {
                id: "background",
                type: "background",
                paint: { "background-color": "#e8dcc8" },
            },
            {
                id: "osm",
                type: "raster",
                source: "osm",
                layout: { visibility: initial.baseLayer === "osm" ? "visible" : "none" },
            },
            {
                id: "imagery",
                type: "raster",
                source: "imagery",
                layout: { visibility: initial.baseLayer === "imagery" ? "visible" : "none" },
            },
            {
                id: "hillshade",
                type: "hillshade",
                source: "hillshadeDem",
                layout: { visibility: initial.hillshade ? "visible" : "none" },
                paint: { "hillshade-shadow-color": "#444444" },
            },
        ],
    },
    center: [initial.lon, initial.lat],
    zoom: initial.zoom,
    pitch: initial.pitch,
    bearing: initial.bearing,
    maxPitch: 85,
});
// For the console, and for scripts that drive the map to measure it
globalThis.porterMap = map;

map.on("moveend", updateURL);
map.on("pitchend", updateURL);
map.on("rotateend", updateURL);
map.addControl(new maplibregl.NavigationControl({ visualizePitch: true }));
map.addControl(new maplibregl.ScaleControl());

map.on("load", () => {
    map.setTerrain({ source: "terrainDem", exaggeration: 0.5 });
    map.setSky({
        "sky-color": "#196bc4",
        "sky-horizon-blend": 0.5,
        "horizon-color": "#e8dcc8",
        "horizon-fog-blend": 0.5,
        "fog-color": "#d8d8d8",
        "fog-ground-blend": 0.5,
    });

    showFeatureLayer();

    map.on("click", (e) => {
        const bbox = [
            [e.point.x - 5, e.point.y - 5],
            [e.point.x + 5, e.point.y + 5]
        ];
        const layers = FEATURE_LAYERS.filter((layer) => map.getLayer(layer));
        if (!layers.length) return;
        const features = map.queryRenderedFeatures(bbox, { layers });
        if (!features.length) return;

        const feature = features[0];
        const props = feature.properties;

        let tableHtml = '<table class="feature-table"><tbody>';
        for (const [key, value] of Object.entries(props)) {
            tableHtml += `<tr><th>${key}</th><td>${value}</td></tr>`;
        }
        tableHtml += '</tbody></table>';

        new maplibregl.Popup({ maxWidth: "300px" })
            .setLngLat(e.lngLat)
            .setHTML(tableHtml)
            .addTo(map);
    });

    for (const layer of FEATURE_LAYERS) {
        map.on("mouseenter", layer, () => {
            map.getCanvas().style.cursor = "pointer";
        });
        map.on("mouseleave", layer, () => {
            map.getCanvas().style.cursor = "";
        });
    }

    map.on("moveend", refresh);
    map.on("zoom", updateFeatureHint);
});

const FEATURE_LAYERS = [
    "features-poly",
    "features-outline",
    "features-line",
    "features-line-hitbox",
    "features-point",
    "features-point-hitbox",
];
// Without vector tiles, features are fetched for the view, from this zoom
const GEOJSON_MIN_ZOOM = 13.5;

// Counts the feature layers shown: opening an archive takes a moment, and
// another layer may be chosen meanwhile
let featureLayerShown = 0;

// Draw the chosen feature layer: from its vector tiles if it has them, or
// else from GeoJSON fetched for the view
async function showFeatureLayer() {
    const shown = ++featureLayerShown;
    for (const layer of FEATURE_LAYERS) {
        if (map.getLayer(layer)) map.removeLayer(layer);
    }
    if (map.getSource("features")) map.removeSource("features");
    featureMinZoom = null;
    updateFeatureHint();
    if (currentFeatureLayer === "none") return;

    let source = { type: "geojson", data: { type: "FeatureCollection", features: [] } };
    let sourceLayer = null;
    let minZoom = GEOJSON_MIN_ZOOM;
    if (currentFeatureTilesUrl) {
        const url = currentFeatureTilesUrl;
        // The archive says which zooms it has, and its layer's name
        let archive = pmtilesProtocol.get(url);
        if (!archive) {
            archive = new PMTiles(url);
            pmtilesProtocol.add(archive);
        }
        try {
            const [header, metadata] = await Promise.all([archive.getHeader(), archive.getMetadata()]);
            sourceLayer = metadata.vector_layers[0].id;
            minZoom = header.minZoom;
            source = { type: "vector", url: `pmtiles://${url}` };
        } catch (e) {
            console.error("Failed to open", url, e);
            return;
        }
        if (shown !== featureLayerShown) return;
    }
    featureMinZoom = minZoom;

    map.addSource("features", source);
    const addLayer = (layer) => {
        map.addLayer({
            source: "features",
            ...(sourceLayer ? { "source-layer": sourceLayer } : {}),
            ...layer,
        });
    };
    const polygons = ["==", ["geometry-type"], "Polygon"];
    const lines = ["==", ["geometry-type"], "LineString"];
    const points = ["==", ["geometry-type"], "Point"];
    const rounded = { "line-cap": "round", "line-join": "round" };
    addLayer({
        id: "features-poly",
        type: "fill",
        filter: polygons,
        // The fill's own outline, a pixel wide: its colors are set with the
        // fill's, in updateFeatureStyle
        paint: { "fill-color": "#e55", "fill-opacity": FILL_OPACITY },
    });
    addLayer({
        id: "features-outline",
        type: "line",
        minzoom: WIDE_OUTLINE_ZOOM,
        filter: polygons,
        layout: rounded,
        paint: {
            "line-color": "#e55",
            "line-width": byZoom(1.5, WIDE_OUTLINE_ZOOM, 1, 16, 2, 18, 3.5),
        },
    });
    addLayer({
        id: "features-line",
        type: "line",
        filter: lines,
        layout: rounded,
        paint: { "line-color": "#e55", "line-width": LINE_WIDTH, "line-opacity": LINE_OPACITY },
    });
    addLayer({
        id: "features-line-hitbox",
        type: "line",
        filter: lines,
        layout: rounded,
        paint: { "line-color": "transparent", "line-width": 15 },
    });
    addLayer({
        id: "features-point",
        type: "circle",
        filter: points,
        paint: {
            "circle-color": "#e55",
            "circle-radius": POINT_RADIUS,
            "circle-opacity": LINE_OPACITY,
            "circle-stroke-width": POINT_STROKE,
            "circle-stroke-color": "#fff",
            "circle-stroke-opacity": LINE_OPACITY,
        },
    });
    addLayer({
        id: "features-point-hitbox",
        type: "circle",
        filter: points,
        paint: { "circle-color": "transparent", "circle-radius": 15 },
    });

    updateFeatureStyle();
    updateFeatureHint();
    refresh();
}

// Say when the view is too far out for the feature layer
function updateFeatureHint() {
    const hint = document.getElementById("feature-hint");
    if (!hint) return;
    const tooFar = featureMinZoom !== null && map.getZoom() < featureMinZoom;
    hint.textContent = tooFar ? `Zoom in to ${featureMinZoom} to see features` : "";
    hint.style.display = tooFar ? "" : "none";
}

let abortCtrl = null;

// Fetch the view's features, for a layer without vector tiles
async function refresh() {
    const source = map.getSource("features");
    if (!source || source.type !== "geojson") return;
    if (currentFeatureLayer === "none" || !currentFeatureUrl || map.getZoom() < GEOJSON_MIN_ZOOM) {
        source.setData({ type: "FeatureCollection", features: [] });
        return;
    }

    const b = map.getBounds();
    const bbox = [b.getWest(), b.getSouth(), b.getEast(), b.getNorth()].join(",");

    if (abortCtrl) abortCtrl.abort();
    abortCtrl = new AbortController();

    try {
        const res = await fetch(
            `${currentFeatureUrl}?bbox=${bbox}`,
            { signal: abortCtrl.signal }
        );
        const geojson = await res.json();
        if (map.getSource("features") === source) source.setData(geojson);
    } catch (e) {
        if (e.name !== "AbortError") console.error(e);
    }
}

// Class rasters (like land cover) from /layers, also offered as base layers
const classRasterUris = new Map();
// Overlays from /layers, by id: where their tiles are, by language ("" for
// the names as their sources have them)
const overlayUris = new Map();

// Where an overlay's tiles are in the language chosen. By default, in English
// where the overlay has it: its sources' own names are often local ones
// (Bayern, Nürnberg).
const DEFAULT_LANGUAGE = "en";
function overlayUri(uris) {
    return uris.get(overlayLanguage || DEFAULT_LANGUAGE) ?? uris.get("");
}

// Between whole zooms MapLibre shows raster tiles of the nearest zoom,
// shrunk or enlarged to fit: by default from 71% to 141% of their size, and
// names drawn into them with it. This takes a zoom further out sooner, so
// they show at 84% to 168%: never much smaller than they were drawn.
const OVERLAY_ZOOM_BIAS = 0.25;

// Draw an overlay over everything else, or stop. Always with twice the
// pixels: names stay sharp enlarged on any screen, and shrunk on high
// density ones.
function showOverlay(id, shown) {
    if (!mapLoaded) {
        map.once("load", () => showOverlay(id, shown));
        return;
    }
    const name = `overlay-${id}`;
    if (map.getLayer(name)) map.removeLayer(name);
    if (map.getSource(name)) map.removeSource(name);
    if (!shown || !overlayUris.has(id)) return;
    const uris = overlayUris.get(id);
    map.addSource(name, {
        type: "raster",
        tiles: [`${overlayUri(uris)}/{z}/{x}/{y}@2x.png`],
        // A tile size MapLibre takes the zoom of as a quarter zoom out
        tileSize: 256 * 2 ** OVERLAY_ZOOM_BIAS,
        maxzoom: 22,
    });
    // One zoom of tiles across the screen. With terrain on, MapLibre takes
    // tiles farther from the camera from a zoom lower, even looking straight
    // down, where the screen is wide: fine for imagery, but names drawn into
    // those tiles show at twice the size.
    map.setSourceTileLodParams(1, 3, name);
    map.addLayer({ id: name, type: "raster", source: name, paint: { "raster-fade-duration": 0 } });
}

let mapLoaded = false;
map.once("load", () => {
    mapLoaded = true;
});

function setBaseLayer(name) {
    currentBaseLayer = name;
    const baseLayers = ["imagery", "osm"];
    for (const layer of baseLayers) {
        map.setLayoutProperty(
            layer,
            "visibility",
            layer === name ? "visible" : "none",
        );
    }
    for (const btn of document.querySelectorAll("#base-toggle button")) {
        btn.classList.toggle("active", btn.dataset.layer === name);
    }
    setClassRaster(baseLayers.includes(name) ? null : name);
    updateURL();
}

function setClassRaster(name) {
    if (!mapLoaded) {
        map.once("load", () => setClassRaster(name));
        return;
    }
    if (map.getLayer("classes")) map.removeLayer("classes");
    if (map.getSource("classes")) map.removeSource("classes");
    const uri = classRasterUris.get(name);
    if (uri) {
        map.addSource("classes", {
            type: "raster",
            tiles: [`${uri}/{z}/{x}/{y}.png`],
            tileSize: 256,
            maxzoom: 16,
        });
        // Blending class colors would make colors no class has
        map.addLayer(
            {
                id: "classes",
                type: "raster",
                source: "classes",
                paint: { "raster-resampling": "nearest" },
            },
            "hillshade",
        );
    }
}

function toggleHillshade() {
    hillshadeVisible = !hillshadeVisible;
    const next = hillshadeVisible ? "visible" : "none";
    map.setLayoutProperty("hillshade", "visibility", next);
    document
        .getElementById("hillshade-toggle")
        .classList.toggle("active", hillshadeVisible);
    updateURL();
}

let s2Grid = null;
function toggleGrid() {
    gridVisible = !gridVisible;
    if (gridVisible) {
        s2Grid.show();
    } else {
        s2Grid.remove();
    }
    if (map.getLayer('s2-labels')) {
        map.setLayoutProperty('s2-labels', 'visibility', gridVisible ? 'visible' : 'none');
    }
    document
        .getElementById("grid-toggle")
        .classList.toggle("active", gridVisible);
    updateURL();
}

const controls = document.createElement("div");
controls.id = "layer-controls";
controls.innerHTML = `
  <div id="base-toggle" style="display: flex; align-items: center; gap: 4px;">
    <label style="width: 80px;">Base Layer</label>
    <button data-layer="imagery" class="${initial.baseLayer === 'imagery' ? 'active' : ''}">Imagery</button>
    <button data-layer="osm" class="${initial.baseLayer === 'osm' ? 'active' : ''}">OSM</button>
    <button data-layer="none" class="${initial.baseLayer === 'none' ? 'active' : ''}">None</button>
  </div>
  <div id="options-toggle" style="display: flex; align-items: center; gap: 4px; margin-top: 5px;">
    <label style="width: 80px;">Options</label>
    <button id="hillshade-toggle" class="${initial.hillshade ? 'active' : ''}">Hillshade</button>
    <button id="grid-toggle" class="${initial.grid ? 'active' : ''}">S2 grid</button>
  </div>
  <div id="feature-layer-control" style="display: flex; align-items: center; gap: 4px; margin-top: 5px;">
    <label style="width: 80px;">Features</label>
    <select id="feature-layer-select" style="flex-grow: 1; padding: 4px; border: 1px solid #ccc; border-radius: 4px; font-size: 13px;">
    </select>
  </div>
  <div id="feature-hint" style="display: none; color: #666; font-size: 12px;"></div>
  <div id="overlay-toggle" style="display: none; align-items: center; gap: 4px; margin-top: 5px;">
    <label style="width: 80px;">Overlays</label>
    <select id="overlay-language" title="The language of the overlays' names" style="display: none; order: 1;">
      <option value="">Default</option>
    </select>
  </div>
`;
document.body.appendChild(controls);

for (const btn of document.querySelectorAll("#base-toggle button")) {
    btn.addEventListener("click", () => setBaseLayer(btn.dataset.layer));
}
document
    .getElementById("hillshade-toggle")
    .addEventListener("click", toggleHillshade);
document
    .getElementById("grid-toggle")
    .addEventListener("click", toggleGrid);

map.on("mousemove", (e) => {
    document.getElementById("coords").textContent =
        `${e.lngLat.lng.toFixed(5)}, ${e.lngLat.lat.toFixed(5)}`;
});
map.on("zoom", () => {
    document.getElementById("zoom").textContent = map.getZoom().toFixed(2);
});
map.on("error", (e) => console.error("map error:", e.error));

map.on('style.load', () => {
    s2Grid = new S2Grid(map, {
        color: 'rgba(255, 255, 0, 0.5)',
        redraw: 'moveend',
        minResolution: 2,
        maxResolution: 7,
    });
    if (!gridVisible) {
        s2Grid.remove();
    }
});

map.on('sourcedata', (e) => {
    if (
        e.sourceId === 's2-grid' &&
        map.getSource('s2-grid') &&
        !map.getLayer('s2-labels')
    ) {
        map.addLayer({
            id: 's2-labels',
            type: 'symbol',
            source: 's2-grid',
            layout: {
                'text-field': ['get', 's2_token'],
                'text-size': 12,
                'visibility': gridVisible ? 'visible' : 'none',
            },
            paint: {
                'text-halo-color': 'white',        // halo color
                'text-halo-width': 1.5,            // halo width
                'text-halo-blur': 0.5              // optional: smooth halo edges
            },
        });
    }
});

try {
    const res = await fetch("/layers");
    const layers = await res.json();
    const select = document.getElementById("feature-layer-select");

    const noneOpt = document.createElement("option");
    noneOpt.value = "none";
    noneOpt.textContent = "None";
    select.appendChild(noneOpt);

    for (const layer of layers.items) {
        if (!layer.endpoints) continue;
        const ogcEndpoint = layer.endpoints.find((e) => e.type === "ogc_api_features");
        if (ogcEndpoint) {
            const opt = document.createElement("option");
            opt.value = layer.id;
            // Same origin as the page, whatever host it was opened on: the
            // listed URI is built from --base-url, and the CSP allows only
            // this origin
            const uri = new URL(ogcEndpoint.uri, globalThis.location.href).pathname;
            opt.dataset.uri = uri;
            const tilesEndpoint = layer.endpoints.find((e) => e.type === "features_pmtiles_mvt");
            const tilesUri = tilesEndpoint
                ? globalThis.location.origin + new URL(tilesEndpoint.uri, globalThis.location.href).pathname
                : "";
            opt.dataset.tilesUri = tilesUri;
            opt.textContent = layer.description || layer.id;
            if (layer.id === currentFeatureLayer) {
                opt.selected = true;
                currentFeatureUrl = uri;
                currentFeatureTilesUrl = tilesUri || null;
            }
            select.appendChild(opt);
        }
    }

    // Built-in base layers win over class rasters of the same name
    const noneButton = document.querySelector('#base-toggle button[data-layer="none"]');
    const thisLayer = layers.items.find((layer) => layer.id === id);
    for (const endpoint of thisLayer?.endpoints ?? []) {
        if (endpoint.type !== "classes_wmts_simple_png") continue;
        if (["imagery", "osm", "none"].includes(endpoint.name)) continue;
        // Same origin as the other sources: the listed URI is built from --base-url
        classRasterUris.set(endpoint.name, new URL(endpoint.uri, globalThis.location.href).pathname);
        const btn = document.createElement("button");
        btn.dataset.layer = endpoint.name;
        btn.textContent = endpoint.name;
        btn.addEventListener("click", () => setBaseLayer(endpoint.name));
        noneButton.before(btn);
    }
    // Overlays, each a button
    const overlayToggle = document.getElementById("overlay-toggle");
    const overlayLanguages = document.getElementById("overlay-language");
    for (const layer of layers.items) {
        const endpoints = (layer.endpoints ?? []).filter((e) => e.type === "overlay_wmts_simple_png");
        if (!endpoints.length) continue;
        // Same origin as the other sources: the listed URI is built from --base-url
        const uris = new Map(
            endpoints.map((e) => [e.name ?? "", new URL(e.uri, globalThis.location.href).pathname]),
        );
        overlayUris.set(layer.id, uris);
        // Its languages, among those to choose from. The default is English
        // where there is English, so English isn't listed apart.
        if (uris.has(DEFAULT_LANGUAGE)) {
            overlayLanguages.options[0].text = `Default (${DEFAULT_LANGUAGE})`;
        }
        for (const language of uris.keys()) {
            const listed = [...overlayLanguages.options].some((option) => option.value === language);
            if (listed || language === DEFAULT_LANGUAGE) continue;
            overlayLanguages.add(new Option(language, language, false, language === overlayLanguage));
            overlayLanguages.style.display = "";
        }
        const btn = document.createElement("button");
        btn.textContent = layer.description || layer.id;
        btn.classList.toggle("active", shownOverlays.has(layer.id));
        btn.addEventListener("click", () => {
            const shown = !shownOverlays.has(layer.id);
            if (shown) shownOverlays.add(layer.id);
            else shownOverlays.delete(layer.id);
            btn.classList.toggle("active", shown);
            showOverlay(layer.id, shown);
            updateURL();
        });
        overlayToggle.appendChild(btn);
        overlayToggle.style.display = "flex";
        if (shownOverlays.has(layer.id)) showOverlay(layer.id, true);
    }
    overlayLanguages.addEventListener("change", () => {
        overlayLanguage = overlayLanguages.value;
        for (const id of shownOverlays) showOverlay(id, true);
        updateURL();
    });

    // The style may still be loading, so wait to change built-in layers
    if (classRasterUris.has(currentBaseLayer)) {
        setClassRaster(currentBaseLayer);
        for (const btn of document.querySelectorAll("#base-toggle button")) {
            btn.classList.toggle("active", btn.dataset.layer === currentBaseLayer);
        }
    } else if (!["imagery", "osm", "none"].includes(currentBaseLayer)) {
        if (mapLoaded) setBaseLayer("imagery");
        else map.once("load", () => setBaseLayer("imagery"));
    }

    if (currentFeatureLayer !== "none" && !currentFeatureUrl) {
        currentFeatureLayer = "none";
        select.value = "none";
        updateURL();
    }
    // The map may have loaded before the layers were listed
    if (mapLoaded) showFeatureLayer();

    select.addEventListener("change", (e) => {
        currentFeatureLayer = e.target.value;
        const selectedOpt = e.target.options[e.target.selectedIndex];
        currentFeatureUrl = selectedOpt.dataset.uri || null;
        currentFeatureTilesUrl = selectedOpt.dataset.tilesUri || null;
        updateURL();
        if (mapLoaded) showFeatureLayer();
    });
} catch (e) {
    console.error("Failed to load feature layers", e);
}
