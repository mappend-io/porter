# Layer templates

A template lists every layer of a product as layer config fragments that an
instance (one dataset of the product) fills in. See "Templates and instances"
in `docs/guide/layer-definitions.md`. Templates are optional: Porter serves
plain layer configs as well.

- `src/lib.rs`, `src/instance.rs`: the template format and instances, which
  Porter reads. Nothing in them is specific to a product.
- `bundled/`: the templates compiled into Porter (see `BUNDLED_JSON` in
  `src/lib.rs`). Generated: don't edit them by hand.
- `src/owt_refined.rs`, `src/bin/make-refined-template.rs`: the generator of
  templates for OWT Refined terrain packs, and only those. The packs'
  conventions (archive names, what each layer's tileset says, which layers
  place models, leaving out the data model's internal features) are written
  there as code. What varies between datasets is
  given: the OWT data model they were built with, the terrain's leaf level,
  leaf texture resolution (which also give every layer's geometric error, as
  dapper computes it), imagery format, and how the packs hold models.
- `owt_refined/`: data it compiles in: the tileset metadata schema and the
  land cover colors.

The bundled Refined templates:

| Template | dapper preset | Terrain leaf | Imagery | Models | Data model |
| --- | --- | --- | --- | --- | --- |
| `refined-ste-8.0-ngc` | `release-8.0-ngc` | S2 L12, 1.0m | JPEG | Referenced by points, inlined by Porter | Release 10.0.0 |
| `refined-ste-8.0-owt-o` | `release-8.0-owt-o` | S2 L13, 0.5m (1.0m away from extracted sources) | WebP | Buildings inlined by the packs (`BuildingMdl.3tz`); `extracted_veg`, `extracted_bridges` | Release 10.0.0 |
| `refined-ste-8.0-rvct` | `release-8.0` | S2 L13, 0.5m | JPEG | Referenced by points, inlined by Porter | Release 8.0.0 |

Regenerate them with `just templates` (or `just template-ngc`, …). The
Justfile names the data models, which aren't in this repository: it looks in
dapper's `share/owt/data_model` under your home directory, or in
`OWT_DATA_MODELS`. Nothing checks that a bundled template is current, so
regenerate and commit together.

To add a template, add a recipe to the Justfile, generate it into `bundled/`,
and list it in `BUNDLED_JSON`.
