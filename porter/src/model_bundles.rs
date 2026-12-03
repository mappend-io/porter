//! Model bundles: for a GeoJSON layer whose points place models (`OWT_MDL`),
//! every model the points in a cell place, as one small 3TZ of the models'
//! archive entries as stored. A client reads a cell's bundle in one request
//! instead of a request per model, and since it's keyed by the cell, it's the
//! same request from every client, cached as tiles are.
//!
//! A layer's `modelBundleLevel` sets the level of its bundles' cells; bundles
//! are served beside its GeoJSON, at `c/{token}/{face}/{level}/{col}/{row}.models`.
//! Each model is in the bundle under its path in the package's archive
//! (`models/Population/Building/<uuid>.glb`), where the points' `OWT_MDL`
//! resolves. Textures aren't bundled: they repeat across cells, and are read
//! by their URLs as before.

use crate::app_state::AppState;
use crate::inline_owt_referenced_models::{source_geojson_uri, source_placements};
use crate::layer_definition::LayerDefinition;
use crate::s2_utils::{cell_id_from_face_level_col_row, is_valid_cell};
use crate::utils::read_error_status;
use axum::http::StatusCode;
use bytes::Bytes;
use iri_string::types::UriAbsoluteStr;
use metrics::counter;
use s2::cellid::CellID;
use std::collections::BTreeSet;

const EXTENSION: &str = ".models";

/// Whether a content path from a request is a bundle's
pub fn is_bundle(rest: &str) -> bool {
    rest.ends_with(EXTENSION)
}

/// The cell of a `{face}/{level}/{col}/{row}.models` path
fn bundle_cell(rest: &str) -> Option<CellID> {
    let parts = rest
        .strip_suffix(EXTENSION)?
        .split('/')
        .map(|part| part.parse::<i32>().ok())
        .collect::<Option<Vec<_>>>()?;
    let [face, level, col, row] = parts.as_slice() else {
        return None;
    };
    let face = u8::try_from(*face).ok()?;
    is_valid_cell(face, *level, *col, *row)
        .then(|| cell_id_from_face_level_col_row(face, *level, *col, *row))
}

/// A URI's path in the archive at `archive`, if it's in it
fn path_in_archive<'a>(archive: &str, uri: &'a str) -> Option<&'a str> {
    uri.strip_prefix(archive)?.strip_prefix('/')
}

/// The bundle at `rest` in the package `token`, whose tileset is at `root`.
/// A cell without models has an empty bundle; a cell that isn't at the
/// layer's bundle level, or in the package, has none.
pub async fn bundle(
    app_state: &AppState,
    layer_def: &LayerDefinition,
    token: &str,
    root: &UriAbsoluteStr,
    rest: &str,
) -> Result<Bytes, StatusCode> {
    let level = layer_def.model_bundle_level.ok_or(StatusCode::NOT_FOUND)?;
    let cell = bundle_cell(rest).ok_or(StatusCode::NOT_FOUND)?;
    let package = cell.parent(layer_def.source_s2_content_package_level as u64);
    if cell.level() as i32 != level || package.to_token() != token {
        return Err(StatusCode::NOT_FOUND);
    }

    let geojson_uri = source_geojson_uri(root, cell, layer_def.source_s2_content_max_level)?;
    let placements = source_placements(app_state, &geojson_uri).await?;
    let model_uris: BTreeSet<_> = placements
        .iter()
        .filter(|p| p.in_cell(cell))
        .map(|p| p.model_uri.clone())
        .collect();

    // Paths in the bundle are paths in the package's archive
    let archive = root.as_str().rsplit_once('/').map_or("", |(dir, _)| dir);
    let in_archive = |uri| path_in_archive(archive, uri);
    let uris: Vec<&UriAbsoluteStr> = model_uris
        .iter()
        .map(|uri| uri.as_ref())
        .filter(|uri: &&UriAbsoluteStr| {
            let inside = in_archive(uri.as_str()).is_some();
            if !inside {
                tracing::debug!("Model {uri} isn't in its points' archive, so isn't bundled");
            }
            inside
        })
        .collect();

    let entries = app_state.resource_loader.read_many_entries(&uris).await;
    let mut found = vec![];
    for uri in &uris {
        match entries.get(*uri) {
            Some(Ok(entry)) => found.push((in_archive(uri.as_str()).unwrap_or_default(), entry)),
            Some(Err(e)) if e.is_not_found() => {
                tracing::debug!("Model {uri} isn't there, so isn't bundled");
            }
            Some(Err(e)) => return Err(read_error_status(e)),
            None => return Err(StatusCode::INTERNAL_SERVER_ERROR),
        }
    }

    let bytes = resource_io::archive_writer::write_3tz(&found).map_err(|e| {
        tracing::warn!("Bundle {rest} of {} failed: {e}", layer_def.id);
        StatusCode::INTERNAL_SERVER_ERROR
    })?;
    counter!("porter_model_bundles_total").increment(1);
    counter!("porter_model_bundle_models_total").increment(found.len() as u64);
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundle_paths_name_cells() {
        assert!(is_bundle("1/14/13656/13112.models"));
        assert!(!is_bundle("1/14/13656/13112.geojson"));
        assert_eq!(
            bundle_cell("1/14/13656/13112.models"),
            Some(cell_id_from_face_level_col_row(1, 14, 13656, 13112))
        );
        for bad in [
            "1/14/13656.models",
            "6/14/1/1.models",
            "1/14/99999/1.models",
            "1/14/a/1.models",
            "../14/1/1.models",
        ] {
            assert_eq!(bundle_cell(bad), None, "{bad}");
        }
    }
}
