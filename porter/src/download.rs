//! Downloads of whole content packages: a package's folder as a tar archive,
//! streamed from its files as they are.
//!
//! Nothing is compressed, copied or stored: the files are already
//! compressed (`.3tz` archives), and are sent byte for byte, so a package's
//! own checksums (`sha256.txt`) still hold. The archive's layout follows
//! from the folder's listing alone, each file's header and then its bytes,
//! so its length is known before a byte is read, and any range of it can be
//! answered: a download that breaks off can carry on where it stopped.

use crate::layer_definition::LayerDefinition;
use bytes::{Bytes, BytesMut};
use futures::stream::{self, BoxStream, StreamExt, TryStreamExt};
use iri_string::types::UriAbsoluteStr;
use moka::future::Cache;
use resource_io::{Error, FolderFile, ResourceLoader};
use s2::cellid::CellID;
use serde::Serialize;
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

/// Tar archives are made of blocks this long
const BLOCK: u64 = 512;
/// The largest size a header's size field holds: 11 octal digits
const MAX_USTAR_SIZE: u64 = 0o777_7777_7777;
/// How many files are being opened ahead of the one being sent: each is a
/// request to S3, and small files would otherwise wait on one another
const OPEN_AHEAD: usize = 4;
/// How long a folder's listing is kept: a download that resumes, or one read
/// by several ranges at once, lists it once
const LISTING_TTL: Duration = Duration::from_secs(60);

/// A package's folder: where it is, and what it's called in an archive
#[derive(Clone, Debug, PartialEq)]
pub struct PackageFolder {
    /// Where its files are, ending in /
    pub uri: String,
    /// The path its files have in the archive: the folder's own path, from
    /// the part with the package's token on, `product_package_34694/vricon_ste_refined`
    pub path: String,
    /// The archive's name: that part, `product_package_34694`
    pub name: String,
}

/// The folder of a package of an instance: its `sourceRoot`, which is the
/// package's root, with the package's token. `None` if the source root
/// isn't a folder with the token in its path.
pub fn package_folder(source_root: &str, token: &str) -> Option<PackageFolder> {
    let at = source_root.find("{CONTENT_ROOT_TOKEN}")?;
    if !source_root.ends_with('/') {
        return None;
    }
    let start = source_root[..at].rfind('/')? + 1;
    let uri = source_root.replace("{CONTENT_ROOT_TOKEN}", token);
    let path = source_root[start..].replace("{CONTENT_ROOT_TOKEN}", token);
    let path = path.trim_end_matches('/').to_string();
    let name = path.split('/').next()?.to_string();
    Some(PackageFolder { uri, path, name })
}

/// The package token in an archive's name, without `.tar`: the name itself,
/// or the token in the place the source root's folder name has it
/// (`S2L7_34694` for `…/S2L7_{CONTENT_ROOT_TOKEN}/`). `None` for any other
/// name, so a package has one name besides its token.
pub fn token_in_name<'a>(source_root: &str, name: &'a str) -> Option<&'a str> {
    if !name.is_empty() && name.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Some(name);
    }
    let at = source_root.find("{CONTENT_ROOT_TOKEN}")?;
    let start = source_root[..at].rfind('/')? + 1;
    let end = at + source_root[at..].find('/')?;
    let (prefix, suffix) = source_root[start..end].split_once("{CONTENT_ROOT_TOKEN}")?;
    let token = name.strip_prefix(prefix)?.strip_suffix(suffix)?;
    (!token.is_empty()).then_some(token)
}

/// Whether `token` names one of a layer's packages: a cell at its package
/// level, written as S2 writes it, that its coverage reaches
pub fn is_package(layer: &LayerDefinition, token: &str) -> bool {
    let hex = token
        .bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    if token.is_empty() || token.len() > 16 || !hex {
        return false;
    }
    let cell = s2::cellid::CellID::from_token(token);
    cell.is_valid()
        && cell.level() as i32 == layer.source_s2_content_package_level
        && cell.to_token() == token
        && layer.coverage_cell_union().intersects_cellid(&cell)
}

/// A field of a tar header: `value` in octal, `len - 1` digits and a NUL
fn octal(field: &mut [u8], value: u64) {
    let digits = format!("{value:0width$o}", width = field.len() - 1);
    field[..digits.len()].copy_from_slice(digits.as_bytes());
}

/// A PAX extended header's record: its own length counts itself
fn pax_record(key: &str, value: &str) -> String {
    let body = format!(" {key}={value}\n");
    let mut len = body.len();
    while (len.to_string().len() + body.len()) != len {
        len = len.to_string().len() + body.len();
    }
    format!("{len}{body}")
}

/// Padding to the end of a block
fn padding(len: u64) -> u64 {
    (BLOCK - len % BLOCK) % BLOCK
}

/// One header block
fn header_block(name: &[u8], prefix: &[u8], size: u64, mtime: i64, kind: u8) -> [u8; 512] {
    let mut block = [0u8; 512];
    block[..name.len()].copy_from_slice(name);
    octal(&mut block[100..108], 0o644);
    octal(&mut block[108..116], 0);
    octal(&mut block[116..124], 0);
    octal(&mut block[124..136], size);
    octal(&mut block[136..148], mtime.max(0) as u64);
    block[156] = kind;
    block[257..263].copy_from_slice(b"ustar\0");
    block[263..265].copy_from_slice(b"00");
    block[345..345 + prefix.len()].copy_from_slice(prefix);
    // The checksum is of the block with its own field as spaces
    block[148..156].fill(b' ');
    let sum: u32 = block.iter().map(|&b| b as u32).sum();
    let digits = format!("{sum:06o}\0 ");
    block[148..156].copy_from_slice(digits.as_bytes());
    block
}

/// What goes before a file's bytes in the archive: its header, after an
/// extended (PAX) header where its path or size doesn't fit in one
fn file_header(path: &str, size: u64, mtime: i64) -> Bytes {
    let bytes = path.as_bytes();
    // A path of up to 255 bytes fits split at a / into a prefix and a name
    let split = match bytes.len() {
        0..=100 => Some((&b""[..], bytes)),
        _ => (0..bytes.len())
            .rev()
            .filter(|&i| bytes[i] == b'/')
            .map(|i| (&bytes[..i], &bytes[i + 1..]))
            .find(|(prefix, name)| prefix.len() <= 155 && name.len() <= 100 && !name.is_empty()),
    };
    let mut out = BytesMut::new();
    let mut records = String::new();
    if split.is_none() {
        records.push_str(&pax_record("path", path));
    }
    if size > MAX_USTAR_SIZE {
        records.push_str(&pax_record("size", &size.to_string()));
    }
    if !records.is_empty() {
        let name = format!("PaxHeaders/{}", path.rsplit('/').next().unwrap_or(path));
        let name = &name.as_bytes()[..name.len().min(100)];
        out.extend_from_slice(&header_block(name, b"", records.len() as u64, mtime, b'x'));
        out.extend_from_slice(records.as_bytes());
        out.extend_from_slice(&vec![0; padding(records.len() as u64) as usize]);
    }
    // Where an extended header has them, these are only stand-ins
    let (prefix, name) = split.unwrap_or((b"", &bytes[bytes.len().saturating_sub(100)..]));
    let header_size = if size > MAX_USTAR_SIZE { 0 } else { size };
    out.extend_from_slice(&header_block(name, prefix, header_size, mtime, b'0'));
    out.freeze()
}

/// A file in the archive: its header, where that starts, and where it is
#[derive(Debug)]
struct Entry {
    file: FolderFile,
    header: Bytes,
    /// Where its header starts in the archive
    offset: u64,
}

impl Entry {
    fn data_offset(&self) -> u64 {
        self.offset + self.header.len() as u64
    }

    fn end(&self) -> u64 {
        self.data_offset() + self.file.size + padding(self.file.size)
    }
}

/// A part of a range of the archive
#[derive(Debug, PartialEq)]
enum Piece {
    Bytes(Bytes),
    /// Bytes of the file of entry `entry`
    File {
        entry: usize,
        offset: u64,
        len: u64,
    },
}

/// A package folder as a tar archive: where each of its files goes in it
#[derive(Debug)]
pub struct PackageArchive {
    pub folder: PackageFolder,
    entries: Vec<Entry>,
    pub len: u64,
    /// Changes whenever any file does
    pub etag: String,
}

/// The most packages one list of tokens can name: as many as an L1 cell
/// has, at L7
pub const MAX_PACKAGES: usize = 4096;

/// What a list of S2 tokens comes to, of an instance's packages
#[derive(Debug, Default, PartialEq, Serialize)]
pub struct Resolved {
    /// The packages' tokens, in the order the list named them, each once
    pub packages: Vec<String>,
    /// What each thing in the list was taken as
    pub inputs: Vec<Input>,
}

/// A thing in a list of tokens, and what it was taken as
#[derive(Debug, PartialEq, Serialize)]
pub struct Input {
    /// As it was given
    pub input: String,
    /// The S2 cell it names, as S2 writes its token
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cell: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub level: Option<u64>,
    /// How many packages it added to the list: none if they were listed
    /// already, or it named none
    pub packages: usize,
    /// Why it named none, where that wasn't for being listed already
    #[serde(skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
}

/// The token in something a person might paste for a package: a token
/// (`34694`), or a package's folder or archive (`product_package_34694`,
/// `S2L7_34694/`, `…/34694.tar`)
fn token_of(word: &str) -> &str {
    let word = word.trim().trim_end_matches('/');
    let word = word.strip_suffix(".tar").unwrap_or(word);
    word.rsplit(['/', '_']).next().unwrap_or(word)
}

/// The packages of `layer`'s that a list of S2 tokens names, separated by
/// spaces, commas, semicolons or lines. A cell at the packages' level is a
/// package; a smaller one, the package it's in; a larger one, every package
/// in it. Only the packages its coverage reaches, and no more than
/// `MAX_PACKAGES`.
pub fn resolve_tokens(text: &str, layer: &LayerDefinition) -> Resolved {
    let level = layer.source_s2_content_package_level.max(0) as u64;
    let coverage = layer.coverage_cell_union();
    let mut resolved = Resolved::default();
    let mut listed = HashSet::new();
    let separators = |c: char| c.is_whitespace() || c == ',' || c == ';';
    for word in text.split(separators).filter(|word| !word.is_empty()) {
        let mut input = Input {
            input: word.to_string(),
            cell: None,
            level: None,
            packages: 0,
            problem: None,
        };
        let token = token_of(word).to_ascii_lowercase();
        let hex =
            !token.is_empty() && token.len() <= 16 && token.bytes().all(|b| b.is_ascii_hexdigit());
        let cell = CellID::from_token(&token);
        if !hex || !cell.is_valid() {
            input.problem = Some("not an S2 token".to_string());
            resolved.inputs.push(input);
            continue;
        }
        input.cell = Some(cell.to_token());
        input.level = Some(cell.level());
        // The packages it names that the coverage reaches: as configured,
        // not as found, so a package may not be there
        let covered: Vec<CellID> = match cell.level() >= level {
            true => vec![cell.parent(level)],
            false => {
                let end = cell.child_end_at_level(level);
                std::iter::successors(Some(cell.child_begin_at_level(level)), |c| Some(c.next()))
                    .take_while(|c| *c != end)
                    .collect()
            }
        }
        .into_iter()
        .filter(|c| coverage.intersects_cellid(c))
        .filter(|c| !listed.contains(c))
        .collect();
        if !coverage.intersects_cellid(&cell) {
            input.problem = Some("outside the instance's coverage".to_string());
        } else if resolved.packages.len() + covered.len() > MAX_PACKAGES {
            input.problem = Some(format!(
                "{} packages, more than the {MAX_PACKAGES} a list can have: give smaller cells",
                covered.len()
            ));
            resolved.inputs.push(input);
            continue;
        }
        for package in covered {
            if listed.insert(package) {
                resolved.packages.push(package.to_token());
                input.packages += 1;
            }
        }
        resolved.inputs.push(input);
    }
    resolved
}

static ZEROS: [u8; 1024] = [0; 1024];

impl PackageArchive {
    pub fn new(folder: PackageFolder, files: Vec<FolderFile>) -> Self {
        let mut offset = 0;
        let mut hasher = blake3::Hasher::new();
        let entries = files
            .into_iter()
            .map(|file| {
                for part in [file.path.as_bytes(), file.version.as_bytes()] {
                    hasher.update(&(part.len() as u64).to_le_bytes());
                    hasher.update(part);
                }
                hasher.update(&file.size.to_le_bytes());
                let path = format!("{}/{}", folder.path, file.path);
                let header = file_header(&path, file.size, file.modified);
                let entry = Entry {
                    file,
                    header,
                    offset,
                };
                offset = entry.end();
                entry
            })
            .collect();
        PackageArchive {
            folder,
            entries,
            // Two blocks of zeros end it
            len: offset + 2 * BLOCK,
            etag: format!("\"{}\"", &hasher.finalize().to_hex()[..32]),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// What `len` bytes from `start` are made of
    fn pieces(&self, start: u64, len: u64) -> Vec<Piece> {
        let end = (start + len).min(self.len);
        let mut pieces = vec![];
        let zeros = |pieces: &mut Vec<Piece>, from: u64, to: u64| {
            let mut at = from;
            while at < to {
                let n = (to - at).min(ZEROS.len() as u64);
                pieces.push(Piece::Bytes(Bytes::from_static(&ZEROS[..n as usize])));
                at += n;
            }
        };
        // The first entry that ends after `start`
        let first = self.entries.partition_point(|entry| entry.end() <= start);
        for (index, entry) in self.entries.iter().enumerate().skip(first) {
            if entry.offset >= end {
                break;
            }
            let clamp = |from: u64, to: u64| (from.max(start), to.min(end));
            let (from, to) = clamp(entry.offset, entry.data_offset());
            if from < to {
                let header = entry
                    .header
                    .slice((from - entry.offset) as usize..(to - entry.offset) as usize);
                pieces.push(Piece::Bytes(header));
            }
            let data_end = entry.data_offset() + entry.file.size;
            let (from, to) = clamp(entry.data_offset(), data_end);
            if from < to {
                let offset = from - entry.data_offset();
                pieces.push(Piece::File {
                    entry: index,
                    offset,
                    len: to - from,
                });
            }
            let (from, to) = clamp(data_end, entry.end());
            zeros(&mut pieces, from, to);
        }
        let trailer = self.len - 2 * BLOCK;
        let (from, to) = (start.max(trailer), end);
        zeros(&mut pieces, from, to);
        pieces
    }

    /// `len` bytes of the archive from `start`, read from the files as
    /// they're sent. A file that changed since it was listed ends the stream
    /// with an error, rather than sending another version's bytes.
    pub fn stream(
        self: Arc<Self>,
        loader: ResourceLoader,
        start: u64,
        len: u64,
    ) -> BoxStream<'static, Result<Bytes, Error>> {
        let pieces = self.pieces(start, len);
        let opened = stream::iter(pieces).map(move |piece| {
            let (archive, loader) = (self.clone(), loader.clone());
            async move {
                type Opened = Result<BoxStream<'static, Result<Bytes, Error>>, Error>;
                let (entry, offset, len) = match piece {
                    Piece::Bytes(bytes) => {
                        return Opened::Ok(stream::once(async { Ok(bytes) }).boxed());
                    }
                    Piece::File { entry, offset, len } => (&archive.entries[entry], offset, len),
                };
                let uri = format!("{}{}", archive.folder.uri, entry.file.path);
                let uri = UriAbsoluteStr::new(&uri).map_err(Error::InvalidUri)?;
                let version = Some(entry.file.version.as_str());
                let chunks = loader.stream_range_async(uri, version, offset, len).await?;
                Opened::Ok(exactly(chunks, len, entry.file.path.clone()))
            }
        });
        opened.buffered(OPEN_AHEAD).try_flatten().boxed()
    }
}

/// `chunks`, which must come to `len` bytes: an error if they don't
fn exactly(
    chunks: BoxStream<'static, Result<Bytes, Error>>,
    len: u64,
    path: String,
) -> BoxStream<'static, Result<Bytes, Error>> {
    // (what's left of the stream, bytes sent so far): none left once it's
    // ended, or gone wrong
    let checked = stream::unfold((Some(chunks), 0u64), move |(chunks, sent)| {
        let path = path.clone();
        async move {
            let mut chunks = chunks?;
            match chunks.next().await {
                Some(Ok(chunk)) if sent + chunk.len() as u64 <= len => {
                    let sent = sent + chunk.len() as u64;
                    Some((Ok(chunk), (Some(chunks), sent)))
                }
                Some(Ok(_)) => Some((Err(changed(&path)), (None, sent))),
                Some(Err(e)) => Some((Err(e), (None, sent))),
                None if sent == len => None,
                None => Some((Err(changed(&path)), (None, sent))),
            }
        }
    });
    checked.boxed()
}

fn changed(path: &str) -> Error {
    Error::Io(std::io::Error::other(format!(
        "{path} isn't the length it was listed at: it changed"
    )))
}

/// Packages' listings, kept a minute
#[derive(Clone)]
pub struct Downloads {
    archives: Cache<String, Arc<PackageArchive>>,
}

impl Default for Downloads {
    fn default() -> Self {
        Downloads {
            archives: Cache::builder()
                .max_capacity(1024)
                .time_to_live(LISTING_TTL)
                .build(),
        }
    }
}

impl Downloads {
    /// The package in `folder` as an archive: empty if there's nothing there
    pub async fn archive(
        &self,
        loader: &ResourceLoader,
        folder: PackageFolder,
    ) -> Result<Arc<PackageArchive>, Arc<Error>> {
        let key = format!("{} {}", folder.uri, folder.path);
        let list = async {
            let uri = UriAbsoluteStr::new(&folder.uri).map_err(Error::InvalidUri)?;
            let files = loader.list_folder_async(uri).await?;
            Ok(Arc::new(PackageArchive::new(folder, files)))
        };
        self.archives.try_get_with(key, list).await
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::Read;

    fn file(path: &str, size: u64) -> FolderFile {
        FolderFile {
            path: path.to_string(),
            size,
            modified: 1_765_000_000,
            version: format!("v{size}"),
        }
    }

    /// A folder of files of awkward sizes and paths, and what's in them
    pub(crate) fn package_dir(name: &str) -> (std::path::PathBuf, Vec<(String, Vec<u8>)>) {
        let dir =
            std::env::temp_dir().join(format!("porter-download-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let long = format!("vectors/{}/{}.3tz", "Group".repeat(30), "Layer".repeat(15));
        let files: Vec<(String, Vec<u8>)> = vec![
            ("tileset.json".to_string(), b"{}".to_vec()),
            ("empty.txt".to_string(), vec![]),
            (
                "terrain.3tz".to_string(),
                (0..1_300_000u32).map(|i| (i * 7 % 256) as u8).collect(),
            ),
            (
                "vectors/Navmesh/Navmesh64mSrf.3tz".to_string(),
                vec![42; 512],
            ),
            (
                "vectors/Navmesh/Navmesh32mSrf.3tz".to_string(),
                vec![43; 513],
            ),
            (long, vec![44; 100]),
        ];
        for (path, content) in &files {
            let at = dir.join("product_package_34694").join(path);
            std::fs::create_dir_all(at.parent().unwrap()).unwrap();
            std::fs::write(at, content).unwrap();
        }
        (dir, files)
    }

    async fn whole(
        archive: &Arc<PackageArchive>,
        loader: &ResourceLoader,
        start: u64,
        len: u64,
    ) -> Vec<u8> {
        let chunks: Vec<_> = archive
            .clone()
            .stream(loader.clone(), start, len)
            .collect()
            .await;
        chunks
            .into_iter()
            .map(|chunk| chunk.unwrap())
            .collect::<Vec<_>>()
            .concat()
    }

    /// A folder whose files are under `path` in its archive
    fn folder(uri: String, path: &str) -> PackageFolder {
        let name = path.split('/').next().unwrap().to_string();
        PackageFolder {
            uri,
            path: path.to_string(),
            name,
        }
    }

    #[test]
    fn an_archive_is_named_by_its_token_or_its_folder() {
        let owt_o = "s3://bucket/owt_o_globe_v1/S2L7_{CONTENT_ROOT_TOKEN}/";
        let ngc = "s3://bucket/ngc/product_package_{CONTENT_ROOT_TOKEN}/vricon_ste_refined/";
        assert_eq!(token_in_name(owt_o, "34694"), Some("34694"));
        assert_eq!(token_in_name(owt_o, "S2L7_34694"), Some("34694"));
        assert_eq!(token_in_name(ngc, "product_package_34694"), Some("34694"));
        assert_eq!(token_in_name(ngc, "34694"), Some("34694"));
        // Not another folder's name, nor another way of writing this one's
        for other in [
            "S2L7_34694",
            "package_34694",
            "product_package_",
            "s2l7_34694x",
            "_34694",
            "",
        ] {
            assert_eq!(token_in_name(ngc, other), None, "{other}");
        }
        // A name with the token inside it
        assert_eq!(
            token_in_name("s3://b/pkg-{CONTENT_ROOT_TOKEN}-v2/", "pkg-34694-v2"),
            Some("34694")
        );
    }

    #[test]
    fn a_package_folder_is_its_source_root() {
        let ngc = "s3://bucket/ngc/product_package_{CONTENT_ROOT_TOKEN}/vricon_ste_refined/";
        assert_eq!(
            package_folder(ngc, "34694"),
            Some(PackageFolder {
                uri: "s3://bucket/ngc/product_package_34694/vricon_ste_refined/".to_string(),
                path: "product_package_34694/vricon_ste_refined".to_string(),
                name: "product_package_34694".to_string(),
            })
        );
        let owt_o = "s3://bucket/owt_o_globe_v1/S2L7_{CONTENT_ROOT_TOKEN}/";
        assert_eq!(
            package_folder(owt_o, "1f"),
            Some(folder(
                "s3://bucket/owt_o_globe_v1/S2L7_1f/".to_string(),
                "S2L7_1f"
            ))
        );
        // Not a folder, or not a package's
        assert_eq!(
            package_folder("s3://bucket/tiles/{CONTENT_ROOT_TOKEN}.3tz", "1f"),
            None
        );
        assert_eq!(package_folder("s3://bucket/terrain/", "1f"), None);
    }

    #[test]
    fn long_paths_and_large_files_get_extended_headers() {
        // Short: a header alone
        assert_eq!(file_header("p/tileset.json", 2, 0).len(), 512);
        // Long, but splits at a / into a prefix and a name
        let split = format!("p/{}/name.3tz", "d".repeat(140));
        let header = file_header(&split, 9, 0);
        assert_eq!(header.len(), 512);
        assert_eq!(
            &header[345..345 + 142],
            format!("p/{}", "d".repeat(140)).as_bytes()
        );
        // Too long to split: the path goes in an extended header first
        let long = format!("p/{}.3tz", "x".repeat(300));
        let header = file_header(&long, 9, 0);
        assert_eq!(header[156], b'x');
        assert!(String::from_utf8_lossy(&header).contains(&format!(" path={long}\n")));
        assert_eq!(header.len() % 512, 0);
        // Larger than a header's size field holds: so does its size
        let big = 9 * 1024 * 1024 * 1024u64;
        let header = file_header("p/terrain.3tz", big, 0);
        assert!(String::from_utf8_lossy(&header).contains(&format!(" size={big}\n")));
        assert_eq!(
            &header[header.len() - 512 + 124..header.len() - 512 + 136],
            b"00000000000\0"
        );
        // A record's length counts its own digits
        assert_eq!(pax_record("path", "abc"), "12 path=abc\n");
        let record = pax_record("path", &"y".repeat(91));
        assert_eq!(record.len(), 101);
        assert!(record.starts_with("101 "));
    }

    #[tokio::test]
    async fn a_package_is_a_tar_archive_of_its_folder() {
        let (dir, files) = package_dir("tar");
        let folder_uri = format!("file://{}/product_package_34694/", dir.display());
        let loader = ResourceLoader::new(Default::default()).await;
        let listed = loader
            .list_folder_async(UriAbsoluteStr::new(&folder_uri).unwrap())
            .await
            .unwrap();
        let archive = Arc::new(PackageArchive::new(
            folder(folder_uri.clone(), "product_package_34694"),
            listed,
        ));
        let bytes = whole(&archive, &loader, 0, archive.len).await;
        assert_eq!(bytes.len() as u64, archive.len);

        // As tar reads it: every file, by its path in the folder, whole
        let mut read = tar::Archive::new(bytes.as_slice());
        let mut found = vec![];
        for entry in read.entries().unwrap() {
            let mut entry = entry.unwrap();
            let path = entry.path().unwrap().to_string_lossy().to_string();
            let mut content = vec![];
            entry.read_to_end(&mut content).unwrap();
            assert_eq!(entry.header().mode().unwrap(), 0o644);
            found.push((path, content));
        }
        let mut expected: Vec<_> = files
            .iter()
            .map(|(path, content)| (format!("product_package_34694/{path}"), content.clone()))
            .collect();
        expected.sort();
        assert_eq!(found, expected);

        // Every range of it is those bytes, however it's cut
        let len = archive.len;
        for (start, n) in [
            (0, 1),
            (0, 600),
            (511, 3),
            (1000, 700_000),
            (len - 1500, 1500),
            (len - 1, 1),
            (700, len),
        ] {
            let part = whole(&archive, &loader, start, n).await;
            let end = (start + n).min(len);
            assert_eq!(part, bytes[start as usize..end as usize], "{start}+{n}");
        }

        // The same listing is the same archive, and a change to any file
        // changes its ETag
        let again = PackageArchive::new(
            folder(String::new(), "product_package_34694"),
            archive.entries.iter().map(|e| e.file.clone()).collect(),
        );
        assert_eq!(again.etag, archive.etag);
        let mut changed: Vec<_> = archive.entries.iter().map(|e| e.file.clone()).collect();
        changed[1].version.push('!');
        assert_ne!(
            PackageArchive::new(folder(String::new(), "p"), changed).etag,
            archive.etag
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn a_file_that_changed_since_its_listing_ends_the_download() {
        let (dir, _) = package_dir("changed");
        let folder_uri = format!("file://{}/product_package_34694/", dir.display());
        let loader = ResourceLoader::new(Default::default()).await;
        let listed = loader
            .list_folder_async(UriAbsoluteStr::new(&folder_uri).unwrap())
            .await
            .unwrap();
        let archive = Arc::new(PackageArchive::new(
            folder(folder_uri.clone(), "product_package_34694"),
            listed,
        ));
        // Shorter now than it was
        std::fs::write(dir.join("product_package_34694/tileset.json"), b"{").unwrap();
        let chunks: Vec<_> = archive
            .clone()
            .stream(loader.clone(), 0, archive.len)
            .collect()
            .await;
        assert!(chunks.iter().any(|chunk| chunk.is_err()));
        // Longer
        std::fs::write(dir.join("product_package_34694/tileset.json"), b"{  }").unwrap();
        let chunks: Vec<_> = archive
            .clone()
            .stream(loader, 0, archive.len)
            .collect()
            .await;
        assert!(chunks.iter().any(|chunk| chunk.is_err()));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn ranges_are_pieces_of_headers_files_and_zeros() {
        let archive = PackageArchive::new(
            folder(String::new(), "p"),
            vec![file("a", 10), file("b", 0), file("c", 512)],
        );
        // a: header 0-512, data 512-522, padding to 1024; b: header 1024-1536;
        // c: header 1536-2048, data 2048-2560; then 1024 of zeros
        assert_eq!(archive.len, 3584);
        let files = |pieces: Vec<Piece>| -> Vec<(usize, u64, u64)> {
            pieces
                .into_iter()
                .filter_map(|piece| match piece {
                    Piece::File { entry, offset, len } => Some((entry, offset, len)),
                    Piece::Bytes(_) => None,
                })
                .collect()
        };
        assert_eq!(
            files(archive.pieces(0, archive.len)),
            [(0, 0, 10), (2, 0, 512)]
        );
        assert_eq!(files(archive.pieces(515, 2000)), [(0, 3, 7), (2, 0, 467)]);
        assert_eq!(files(archive.pieces(2100, 10)), [(2, 52, 10)]);
        assert!(files(archive.pieces(2560, 1024)).is_empty());
        let total = |pieces: Vec<Piece>| -> u64 {
            pieces
                .iter()
                .map(|piece| match piece {
                    Piece::Bytes(bytes) => bytes.len() as u64,
                    Piece::File { len, .. } => *len,
                })
                .sum()
        };
        for (start, len) in [(0, 3584), (515, 2000), (3500, 84), (3583, 100), (1000, 1)] {
            assert_eq!(
                total(archive.pieces(start, len)),
                len.min(3584 - start),
                "{start}+{len}"
            );
        }
    }

    /// A layer of an instance's: packages at L7, where `coverage` is
    fn layer_covering(coverage: &[&str]) -> LayerDefinition {
        serde_json::from_value(serde_json::json!({
            "sourceUriContentTemplate": "s3://bucket/product_package_{CONTENT_ROOT_TOKEN}/vricon_ste_refined/terrain.3tz",
            "sourceS2ContentPackageLevel": 7,
            "sourceS2ContentMinLevel": 7,
            "sourceS2ContentMaxLevel": 14,
            "sourceS2ContentExtension": "glb",
            "sourceS2ContentCoverageTokens": coverage,
            "rootGeometricError": 131072,
            "tilesetRootProperty": {},
            "tilesetExtensionsUsed": [],
            "tilesetExtensionsRequired": [],
            "version": 0,
            "assetId": 1,
        }))
        .unwrap()
    }

    #[test]
    fn tokens_are_read_however_they_are_written() {
        let world = layer_covering(&["1", "3", "5", "7", "9", "b"]);
        let packages = |text: &str| resolve_tokens(text, &world).packages;
        let two = ["34694", "3469c"];
        for text in [
            "34694 3469c",
            "34694,3469c",
            "34694, 3469c,",
            "34694;\n3469c\n",
            "\t34694\r\n  3469C  ",
            "product_package_34694 S2L7_3469c/",
            "https://porter/download/ngc/34694.tar s3://b/ngc/product_package_3469c/",
            // Twice is once
            "34694 3469c 34694",
        ] {
            assert_eq!(packages(text), two, "{text:?}");
        }
        assert!(packages("").is_empty() && packages(" , ;\n").is_empty());
    }

    #[test]
    fn cells_of_other_levels_come_to_the_packages_they_cover() {
        let world = layer_covering(&["1", "3", "5", "7", "9", "b"]);
        // Finer: the package each is in
        let l12 = CellID::from_token("34694")
            .child_begin_at_level(12)
            .to_token();
        let l30 = CellID::from_token("3469c")
            .child_begin_at_level(30)
            .to_token();
        let resolved = resolve_tokens(&format!("{l12} {l30}"), &world);
        assert_eq!(resolved.packages, ["34694", "3469c"]);
        assert_eq!(resolved.inputs[0].level, Some(12));
        assert_eq!(resolved.inputs[1].level, Some(30));
        // Coarser: every package in it, in order along the curve
        let l3 = CellID::from_token("34694").parent(3);
        let resolved = resolve_tokens(&l3.to_token(), &world);
        assert_eq!(resolved.packages.len(), 256);
        assert!(resolved.packages.contains(&"34694".to_string()));
        let cells: Vec<CellID> = resolved
            .packages
            .iter()
            .map(|t| CellID::from_token(t))
            .collect();
        assert!(cells.iter().all(|c| c.level() == 7 && l3.contains(c)));
        assert!(cells.windows(2).all(|pair| pair[0] < pair[1]));
        assert_eq!(resolved.inputs[0].packages, 256);
        // A token written with its trailing zeros is the same cell
        assert_eq!(resolve_tokens("3469400000", &world).packages, ["34694"]);
        // Those already listed aren't listed again
        let resolved = resolve_tokens(&format!("34694 {}", l3.to_token()), &world);
        assert_eq!(resolved.packages.len(), 256);
        assert_eq!(
            (resolved.inputs[0].packages, resolved.inputs[1].packages),
            (1, 255)
        );
    }

    #[test]
    fn what_names_no_package_says_why() {
        let taiwan = layer_covering(&["34"]);
        let resolved = resolve_tokens("zz 1f 0 X 3469 34694 7", &taiwan);
        // L6 cell 3469 is the four packages in it; 34694 is one of them
        assert_eq!(resolved.packages, ["34684", "3468c", "34694", "3469c"]);
        let problems: Vec<_> = resolved
            .inputs
            .iter()
            .map(|i| i.problem.as_deref())
            .collect();
        assert_eq!(
            problems,
            [
                Some("not an S2 token"),
                Some("outside the instance's coverage"),
                Some("not an S2 token"),
                Some("not an S2 token"),
                None,
                None,
                Some("outside the instance's coverage"),
            ]
        );
        assert_eq!(
            (resolved.inputs[4].packages, resolved.inputs[5].packages),
            (4, 0)
        );
        // Partly covered: only the packages covered
        let part = layer_covering(&["34694", "3469c"]);
        assert_eq!(resolve_tokens("3469", &part).packages, ["34694", "3469c"]);
        // A face is more packages than a list can have; an L1 cell isn't
        let world = layer_covering(&["1", "3", "5", "7", "9", "b"]);
        let face = resolve_tokens("3", &world);
        assert!(
            face.packages.is_empty()
                && face.inputs[0]
                    .problem
                    .as_deref()
                    .unwrap()
                    .starts_with("16384 packages")
        );
        assert_eq!(resolve_tokens("34", &world).packages.len(), 4096);
        let over = resolve_tokens("34 3c", &world);
        assert_eq!(over.packages.len(), 4096);
        assert!(over.inputs[1].problem.is_some());
    }

    #[test]
    fn only_a_layers_own_packages_are_named() {
        let layer: LayerDefinition = serde_json::from_value(serde_json::json!({
            "sourceUriContentTemplate": "s3://bucket/product_package_{CONTENT_ROOT_TOKEN}/vricon_ste_refined/terrain.3tz",
            "sourceS2ContentPackageLevel": 7,
            "sourceS2ContentMinLevel": 7,
            "sourceS2ContentMaxLevel": 14,
            "sourceS2ContentExtension": "glb",
            "sourceS2ContentCoverageTokens": ["34"],
            "rootGeometricError": 131072,
            "tilesetRootProperty": {},
            "tilesetExtensionsUsed": [],
            "tilesetExtensionsRequired": [],
            "version": 0,
            "assetId": 1,
        }))
        .unwrap();
        assert!(is_package(&layer, "34694"));
        // Not at its package level, outside its coverage, or not a token
        for token in [
            "3469", "346944", "1f", "34694 ", "3469A", "../34694", "", "34694/x",
        ] {
            assert!(!is_package(&layer, token), "{token:?}");
        }
    }
}
