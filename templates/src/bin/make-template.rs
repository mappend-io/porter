//! Generate a layer template from a product's TOML description and the OWT
//! data model it names:
//!
//!     cargo run -p templates --bin make-template -- templates/sources/refined-ste-8.0/product.toml \
//!         --output templates/bundled/refined-ste-8.0.json

use anyhow::{Context, Result};
use clap::Parser;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use templates::generate::{DataModel, Input, Resources, template};

#[derive(Parser)]
#[command(
    about = "Generate a Porter layer template from a product description and the OWT data model"
)]
struct Args {
    /// The product's TOML description
    input: PathBuf,
    /// The data model's single JSON file, instead of the one the TOML names
    #[arg(long)]
    data_model: Option<PathBuf>,
    /// Where to write the template; standard output if not given
    #[arg(long, short)]
    output: Option<PathBuf>,
}

/// `path` from the TOML, relative to its directory, with `~` for home
fn resolve(base: &Path, path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    base.join(path)
}

fn main() -> Result<()> {
    let args = Args::parse();
    let base = args.input.parent().unwrap_or(Path::new("."));
    let input: Input = toml::from_str(
        &std::fs::read_to_string(&args.input)
            .with_context(|| format!("Reading {}", args.input.display()))?,
    )
    .with_context(|| format!("Parsing {}", args.input.display()))?;

    let data_model_path = args
        .data_model
        .unwrap_or_else(|| resolve(base, &input.data_model.path));
    let data_model: DataModel = serde_json::from_slice(
        &std::fs::read(&data_model_path)
            .with_context(|| format!("Reading {}", data_model_path.display()))?,
    )
    .with_context(|| format!("Parsing {}", data_model_path.display()))?;

    let mut class_colors = BTreeMap::new();
    for (name, raster) in &input.terrain.rasters.classes {
        let path = resolve(base, &raster.colors);
        let colors: BTreeMap<String, String> = toml::from_str(
            &std::fs::read_to_string(&path)
                .with_context(|| format!("Reading {}", path.display()))?,
        )
        .with_context(|| format!("Parsing {}", path.display()))?;
        class_colors.insert(name.clone(), colors);
    }

    let schema_path = resolve(base, &input.tileset.schema);
    let tileset_schema = serde_json::from_slice(
        &std::fs::read(&schema_path)
            .with_context(|| format!("Reading {}", schema_path.display()))?,
    )
    .with_context(|| format!("Parsing {}", schema_path.display()))?;
    let resources = Resources {
        class_colors,
        tileset_schema,
    };
    let template = template(&input, &data_model, &resources)?;
    let models = template
        .layers
        .iter()
        .filter(|l| l.name.ends_with("Mdl"))
        .count();
    eprintln!(
        "{}: data model {}, terrain, {} vector layers, {} model layers",
        template.id,
        template.data_model_version,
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
