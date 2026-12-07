//! Generate layer templates from a product's TOML description and the OWT
//! data model it names, one per variant the description has:
//!
//!     cargo run -p templates --bin make-template -- templates/sources/refined-ste-8.0/product.toml \
//!         --output-dir templates/bundled

use anyhow::{Context, Result, bail};
use clap::Parser;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use templates::Template;
use templates::generate::{DataModel, Input, Resources, inputs, template};

#[derive(Parser)]
#[command(
    about = "Generate Porter layer templates from a product description and the OWT data model"
)]
struct Args {
    /// The product's TOML description
    input: PathBuf,
    /// The data model's single JSON file, instead of the one the TOML names
    #[arg(long)]
    data_model: Option<PathBuf>,
    /// Where to write each template, as `{id}.json`
    #[arg(long, conflicts_with = "output")]
    output_dir: Option<PathBuf>,
    /// Where to write the template, for a description without variants;
    /// standard output if neither this nor --output-dir is given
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

fn read(path: &Path) -> Result<Vec<u8>> {
    std::fs::read(path).with_context(|| format!("Reading {}", path.display()))
}

/// The template for one input, with the files it names read
fn generate(
    input: &Input,
    base: &Path,
    data_model_path: Option<&Path>,
    data_models: &mut BTreeMap<PathBuf, DataModel>,
) -> Result<(Template, String)> {
    let data_model_path = data_model_path
        .map(Path::to_path_buf)
        .unwrap_or_else(|| resolve(base, &input.data_model.path));
    if !data_models.contains_key(&data_model_path) {
        let data_model = serde_json::from_slice(&read(&data_model_path)?)
            .with_context(|| format!("Parsing {}", data_model_path.display()))?;
        data_models.insert(data_model_path.clone(), data_model);
    }

    let mut class_colors = BTreeMap::new();
    for (name, raster) in &input.terrain.rasters.classes {
        let path = resolve(base, &raster.colors);
        let colors: BTreeMap<String, String> = toml::from_str(&String::from_utf8(read(&path)?)?)
            .with_context(|| format!("Parsing {}", path.display()))?;
        class_colors.insert(name.clone(), colors);
    }
    let schema_path = resolve(base, &input.tileset.schema);
    let tileset_schema = serde_json::from_slice(&read(&schema_path)?)
        .with_context(|| format!("Parsing {}", schema_path.display()))?;
    let resources = Resources {
        class_colors,
        tileset_schema,
    };
    let data_model = &data_models[&data_model_path];
    let template = template(input, data_model, &resources)
        .with_context(|| format!("Generating {}", input.product.id))?;
    Ok((template, data_model.metadata.version.clone()))
}

fn main() -> Result<()> {
    let args = Args::parse();
    let base = args.input.parent().unwrap_or(Path::new("."));
    let inputs = inputs(&String::from_utf8(read(&args.input)?)?)
        .with_context(|| format!("Parsing {}", args.input.display()))?;
    if inputs.len() > 1 && args.output_dir.is_none() {
        bail!(
            "{} has {} variants: give --output-dir",
            args.input.display(),
            inputs.len()
        );
    }

    let mut data_models = BTreeMap::new();
    for input in &inputs {
        let (template, data_model_version) =
            generate(input, base, args.data_model.as_deref(), &mut data_models)?;
        let models = template
            .layers
            .iter()
            .filter(|l| l.name.ends_with("Mdl"))
            .count();
        eprintln!(
            "{}: data model {}, terrain, {} vector layers, {} model layers",
            template.id,
            data_model_version,
            template.layers.len() - 1 - models,
            models
        );
        let json = serde_json::to_string_pretty(&template)? + "\n";
        let path = match (&args.output_dir, &args.output) {
            (Some(dir), _) => Some(dir.join(format!("{}.json", template.id))),
            (None, path) => path.clone(),
        };
        match path {
            Some(path) => std::fs::write(&path, json)
                .with_context(|| format!("Writing {}", path.display()))?,
            None => print!("{json}"),
        }
    }
    Ok(())
}
