//! Generate a layer template for OWT Refined terrain packs from the OWT data
//! model they were built with. See the Justfile's `templates` recipes for the
//! bundled ones:
//!
//!     cargo run -p templates --bin make-refined-template -- \
//!         --data-model OWT_Data_Model_internal_single_json_….json \
//!         --terrain-leaf-level 12 --leaf-texture-resolution 1.0 \
//!         --id refined-ste-8.0-ngc --name "Refined STE 3D Terrain Pack 8.0 (NGC)" \
//!         --output templates/bundled/refined-ste-8.0-ngc.json

use anyhow::{Context, Result};
use clap::Parser;
use std::path::PathBuf;
use templates::owt_refined::{DataModel, ImageryFormat, LeafTextureResolution, Options, template};

#[derive(Parser)]
#[command(about = "Generate a Porter layer template for OWT Refined terrain packs")]
struct Args {
    /// The OWT data model's single JSON file the packs were built with
    #[arg(long)]
    data_model: PathBuf,
    /// The terrain's deepest S2 level: 12 for NGC, 13 for RVCT
    #[arg(long)]
    terrain_leaf_level: i32,
    /// The terrain's leaf texture resolution in meters: 1.0 for NGC, 0.5 for
    /// RVCT, or the finest and coarsest, 0.5..1.0 for OWT-O
    #[arg(long)]
    leaf_texture_resolution: LeafTextureResolution,
    /// How the packs store the terrain's imagery, in its textures and rasters:
    /// jpg, or webp for OWT-O. The base globe's stays jpg.
    #[arg(long, default_value = "jpg")]
    imagery_format: ImageryFormat,
    /// The F-codes of the point layers whose models the packs inline into
    /// `{Name}Mdl.3tz`, as dapper's `inline_point_models` and
    /// `point_model_f_codes`: AL013 for OWT-O. Not given where points reference
    /// their models (OWT_MDL), as in NGC and RVCT.
    #[arg(long, value_delimiter = ',')]
    inline_point_models: Vec<String>,
    /// The packs hold extracted_veg.3tz and extracted_bridges.3tz, as dapper's
    /// `restore_dhm_models` makes: OWT-O
    #[arg(long)]
    extracted_models: bool,
    /// What instances name the template by
    #[arg(long)]
    id: String,
    #[arg(long)]
    name: String,
    /// As the packs' metadata gives it
    #[arg(long, default_value = "8.0")]
    refined_tp_version: String,
    /// Where to write the template; standard output if not given
    #[arg(long, short)]
    output: Option<PathBuf>,
}

fn main() -> Result<()> {
    let args = Args::parse();
    let data_model: DataModel = serde_json::from_slice(
        &std::fs::read(&args.data_model)
            .with_context(|| format!("Reading {}", args.data_model.display()))?,
    )
    .with_context(|| format!("Parsing {}", args.data_model.display()))?;
    let options = Options {
        id: args.id,
        name: args.name,
        terrain_leaf_level: args.terrain_leaf_level,
        leaf_texture_resolution: args.leaf_texture_resolution,
        imagery_format: args.imagery_format,
        inline_point_models: args.inline_point_models,
        extracted_models: args.extracted_models,
        refined_tp_version: args.refined_tp_version,
    };
    let template = template(&options, &data_model)?;

    // Meshes other than the terrain
    let models = template
        .layers
        .iter()
        .filter(|l| l.name != "terrain" && l.config["sourceS2ContentExtension"] == "glb")
        .count();
    eprintln!(
        "{}: data model {}, terrain to L{}, {} vector layers, {} model layers",
        template.id,
        data_model.metadata.version,
        options.terrain_leaf_level,
        template.layers.len() - 1 - models,
        models
    );
    let json = serde_json::to_string_pretty(&template)? + "\n";
    match args.output {
        Some(path) => {
            std::fs::write(&path, json).with_context(|| format!("Writing {}", path.display()))?
        }
        None => print!("{json}"),
    }
    Ok(())
}
