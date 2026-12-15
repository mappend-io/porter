# What is Porter?

Porter is a 3D Tiles 1.1 tile server that exposes virtual tilesets backed by S3 or local filesystem content, organized via S2 cell tokens. The source tilesets may be stored in 3TZ archives. Porter serves tilesets over HTTP for use with CesiumJS, Cesium for Unreal, Cesium for Unity, and other 3D Tiles consumers, and includes a bundled CesiumJS viewer for quick inspection.

It also transforms data on the fly to expose it via compatibility endpoints for non-3D Tiles consumers. Today, Mapzen Terrarium RGB elevation, WMTS Simple imagery layers, OGC API - Features and vector tiles (as PMTiles archives) are exposed. Porter also draws [overlays](/api/overlays): borders, coastlines and the names of countries, states and cities from vector files such as Natural Earth's, in a choice of languages, as transparent PNG tiles to lay over imagery. And it serves whole [content packages](/api/downloads) as tar archives, streamed from their folders.

3D Tiles glTF content can also be transformed on the fly before it is sent to the consumer.

Layers are described one by one, or, for a product with many layers, as an instance of a template: one file standing for a whole dataset. Porter bundles templates for OWT Refined terrain packs.
