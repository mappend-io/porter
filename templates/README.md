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

## OWT-O 3D surface models

`bundled/owt-o-3dsm.json` is written by hand: its one layer, `surface`, is a
fixed config, and its tileset schema and metadata are copied from a package's
`surface.3tz/tileset.json`. They came from `2026-11-19-pilot_globe/00004`,
built by `Vricon E pilot_globe (38238aedf9bc258c753bbcca9cb081882b5520c7)`.
Every package's schema is the same but for its `id`, which is random, so
the template's is `owt_o_3dsm`. Left out of the metadata, as only a package
can say them: `id`, `created`, `distribution_date`, and the leaf texture
resolutions, about 30m over water and 9m over land.

The packages' tiles go from S2 L0 to L9 over water and L11 over land, each
halving the geometric error of the one above, from 147004.59375 at L0 (the
L0 tile itself says 122368.125). Above L7 a package's tiles cover only its
cell, so Porter serves the base globe there. When a new build changes the
schema, copy it again from one of its packages.
