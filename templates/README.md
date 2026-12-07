# Layer templates

A template lists every layer of a product, like a Refined STE 3D Terrain Pack
8.0, as layer config fragments that an instance (one dataset of the product)
fills in. See "Templates and instances" in `docs/guide/layer-definitions.md`.

- `bundled/`: the generated templates, compiled into Porter (see
  `BUNDLED_JSON` in `src/lib.rs`). Generated: don't edit them by hand.
- `sources/<product>/`: what a product's templates are generated from.
  `product.toml` describes the product and names the OWT data model it's
  built from; the other files are ones it refers to. A product with
  `[variants.<name>]` sections gets a template per variant, `{id}-{name}`,
  each its section merged over the rest: `refined-ste-8.0` has `ngc` (1.0m
  leaf data at L12) and `rvct` (0.5m at L13).

What a product's layers say of themselves (their tilesets' metadata properties
and extensions, their descriptions) is in `product.toml`'s `[tileset]`
sections, not the generator: properties like `refined_tp_version` or
`data_model_version` are set there, and strings can name each layer's
variables, like `{data_model_version}`, `{group}`, `{layer}` or `{fcode}`
(listed at the top of `[tileset]`). The generator only knows how to read the
OWT data model.

To regenerate a template, for example after changing its `product.toml` or
for a new data model:

    cargo run -p templates --bin make-template -- templates/sources/refined-ste-8.0/product.toml \
        --output-dir templates/bundled

The data model isn't in this repository: `product.toml` names where it is,
and `--data-model <file>` gives another. Nothing checks that a bundled
template is current with its sources, so regenerate and commit both together.

To add a template, add its sources, generate it into `bundled/`, and list it in
`BUNDLED_JSON`.
