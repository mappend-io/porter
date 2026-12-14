use bytesize::ByteSize;
use clap::Parser;
use humantime::parse_duration;
use iri_string::types::{UriAbsoluteString, UriRelativeStr};

#[derive(Clone, Debug, Parser)]
#[command(name = "porter")]
#[command(about = "Stream 3D Tiles datasets")]
pub struct Config {
    /// Log level
    #[arg(long, env = "RUST_LOG", default_value = concat!(env!("CARGO_PKG_NAME"), "=info"))]
    pub log_level: String,

    /// Use pretty logging instead of JSON
    #[arg(long, env = "PRETTY_LOG")]
    pub pretty_log: bool,

    /// Listen address
    #[arg(long, env = "LISTEN_ADDR", default_value = "0.0.0.0:3200")]
    pub listen_addr: String,

    /// Public base url, under which every URL Porter hands out is built. May
    /// include a path prefix, e.g. https://example.com/porter
    #[arg(long, env = "BASE_URL", value_parser = parse_base_url)]
    pub base_url: UriAbsoluteString,

    /// Allow CORS from a specific origin, or "*" for any
    #[arg(long, env = "CORS_ORIGIN")]
    pub cors_origin: Option<String>,

    /// Prometheus metrics listen address
    #[arg(long, env = "METRICS_LISTEN_ADDR")]
    pub metrics_listen_addr: Option<String>,

    /// About how many CPU cores to use at once, for serving requests and for
    /// the work behind them (decoding, decompressing, building models). All
    /// of them if not given. Not a hard limit: use a container's CPU limit for one
    #[arg(long, env = "PORTER_CPUS")]
    pub cpus: Option<std::num::NonZeroUsize>,

    /// Location of layer configuration JSON documents
    #[arg(long, env = "LAYER_CONFIG_URI")]
    pub layer_config_uri: String,

    /// How long should layer definitions stay in the cache?
    #[arg(long, env = "LAYER_DEFINITION_TTL", default_value = "5m", value_parser = parse_duration)]
    pub layer_definition_ttl: std::time::Duration,

    /// Bound resource loader block cache
    #[arg(long, env, default_value = "2GiB")]
    pub block_cache_size: ByteSize,

    /// Bound resource loader cache of compressed archive entries, used when
    /// reading many small entries at once, e.g. referenced models
    #[arg(long, env, default_value = "1GiB")]
    pub entry_cache_size: ByteSize,

    /// Bound cache of decoded raster sources, shared by the imagery,
    /// elevation and class tiles cut from them
    #[arg(long, env, default_value = "512MiB")]
    pub raster_source_cache_size: ByteSize,

    /// Bound cache of parsed vector source tiles (GeoJSON), which vector tiles
    /// are cut from
    #[arg(long, env, default_value = "512MiB")]
    pub vector_source_cache_size: ByteSize,

    /// Bound cache of built vector tiles, read as ranges of PMTiles archives
    #[arg(long, env, default_value = "256MiB")]
    pub vector_tile_cache_size: ByteSize,

    /// TLS certificate file path
    #[arg(long, env = "TLS_CERT", requires = "tls_key")]
    pub tls_cert: Option<String>,

    /// TLS private key file path
    #[arg(long, env = "TLS_KEY", requires = "tls_cert")]
    pub tls_key: Option<String>,
}

impl Config {
    pub fn load() -> Config {
        Config::parse()
    }

    /// The public URL of `path`, a path relative to the base URL like
    /// `layers` or `features/collections`. `None` if `path` isn't a valid
    /// relative URI reference, e.g. a layer id with a space in it.
    pub fn public_url(&self, path: &str) -> Option<String> {
        let path = UriRelativeStr::new(path).ok()?;
        Some(path.resolve_against(&self.base_url).to_string())
    }
}

/// An absolute http(s) URL with no query, ending in `/` so that paths resolve
/// beneath it: with `https://example.com/porter`, `layers` is
/// `https://example.com/porter/layers`, not `https://example.com/layers`.
fn parse_base_url(s: &str) -> Result<UriAbsoluteString, String> {
    let uri = UriAbsoluteString::try_from(s.to_string())
        .map_err(|e| format!("{s:?} is not an absolute URL: {e}"))?;
    if !matches!(uri.scheme_str(), "http" | "https") {
        return Err(format!("{s:?} must be an http or https URL"));
    }
    if uri.authority_str().is_none_or(str::is_empty) {
        return Err(format!("{s:?} has no host"));
    }
    if uri.query_str().is_some() {
        return Err(format!("{s:?} must not have a query"));
    }
    if uri.as_str().ends_with('/') {
        return Ok(uri);
    }
    UriAbsoluteString::try_from(format!("{s}/")).map_err(|e| format!("{s:?}: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(base_url: &str) -> Config {
        Config::parse_from([
            "porter",
            "--base-url",
            base_url,
            "--layer-config-uri",
            "file:///layers/",
        ])
    }

    #[test]
    fn public_urls_keep_the_base_path_with_or_without_a_trailing_slash() {
        for base in ["http://localhost:3200", "http://localhost:3200/"] {
            let config = config(base);
            assert_eq!(config.base_url.as_str(), "http://localhost:3200/");
            assert_eq!(
                config.public_url("layers").as_deref(),
                Some("http://localhost:3200/layers")
            );
        }
        for base in ["https://example.com/porter", "https://example.com/porter/"] {
            let config = config(base);
            assert_eq!(config.base_url.as_str(), "https://example.com/porter/");
            assert_eq!(
                config.public_url("features/collections").as_deref(),
                Some("https://example.com/porter/features/collections")
            );
            assert_eq!(
                config.public_url("features").as_deref(),
                Some("https://example.com/porter/features")
            );
        }
        assert_eq!(config("http://localhost:3200").public_url("a b"), None);
    }

    #[test]
    fn base_urls_must_be_absolute_http_without_a_query() {
        assert!(parse_base_url("https://example.com/porter").is_ok());
        assert!(parse_base_url("/porter").is_err());
        assert!(parse_base_url("localhost:3200").is_err());
        assert!(parse_base_url("file:///porter").is_err());
        assert!(parse_base_url("http:///porter").is_err());
        assert!(parse_base_url("https://example.com/?a=1").is_err());
        assert!(parse_base_url("https://example.com/#a").is_err());
    }
}
