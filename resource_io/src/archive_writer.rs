//! Writing small 3TZ archives from entries read out of others, their data as
//! stored: no decompressing or recompressing

use crate::Error;
use crate::archive_entry::{ArchiveEntry, METHOD_STORED, METHOD_ZSTD};
use crate::archive_index::ArchiveIndex;
use bytes::{BufMut, Bytes, BytesMut};

const LFH_SIGNATURE: u32 = 0x04034b50;
const CD_SIGNATURE: u32 = 0x02014b50;
const EOCD_SIGNATURE: u32 = 0x06054b50;
/// The 3TZ index: an entry per file, its path's MD5 and its local header's
/// offset, sorted by hash, as the archive's last entry
const INDEX_NAME: &str = "@3dtilesIndex1@";

/// The zip version needed to extract an entry: zstd's, or deflate's
fn version_needed(method: u16) -> u16 {
    if method == METHOD_ZSTD { 63 } else { 20 }
}

struct Written<'a> {
    path: &'a str,
    method: u16,
    crc32: u32,
    compressed_size: u32,
    uncompressed_size: u32,
    offset: u32,
}

fn too_big() -> Error {
    Error::BadArchive("A 3TZ written here must be under 4GB with under 65,535 entries".into())
}

/// `entry`'s local file header and data, under `name`. Returns where it starts.
fn write_local(out: &mut BytesMut, name: &str, entry: &ArchiveEntry) -> Result<u32, Error> {
    let offset = u32::try_from(out.len()).map_err(|_| too_big())?;
    let size = u32::try_from(entry.data.len()).map_err(|_| too_big())?;
    let name_len = u16::try_from(name.len()).map_err(|_| too_big())?;
    out.put_u32_le(LFH_SIGNATURE);
    out.put_u16_le(version_needed(entry.compression_method));
    out.put_u16_le(0); // flags
    out.put_u16_le(entry.compression_method);
    out.put_u16_le(0); // time
    out.put_u16_le(0x21); // date: 1980-01-01
    out.put_u32_le(entry.crc32);
    out.put_u32_le(size);
    out.put_u32_le(entry.uncompressed_size);
    out.put_u16_le(name_len);
    out.put_u16_le(0); // extra field
    out.put_slice(name.as_bytes());
    out.put_slice(&entry.data);
    Ok(offset)
}

/// A 3TZ archive of `entries`, each under its path. Paths are files'
/// paths in the archive, like `models/Population/Building/a.glb`.
pub fn write_3tz(entries: &[(&str, &ArchiveEntry)]) -> Result<Bytes, Error> {
    let mut out = BytesMut::new();
    let mut written: Vec<Written> = Vec::with_capacity(entries.len() + 1);
    let mut index = Vec::with_capacity(entries.len());
    for (path, entry) in entries {
        let offset = write_local(&mut out, path, entry)?;
        index.push((ArchiveIndex::hash_path(path), offset));
        written.push(Written {
            path,
            method: entry.compression_method,
            crc32: entry.crc32,
            compressed_size: entry.data.len() as u32,
            uncompressed_size: entry.uncompressed_size,
            offset,
        });
    }

    index.sort_by(|a, b| ArchiveIndex::md5_compare(&a.0, &b.0));
    let mut index_data = BytesMut::with_capacity(index.len() * 24);
    for (hash, offset) in &index {
        index_data.put_slice(hash);
        index_data.put_u64_le(u64::from(*offset));
    }
    let index_entry = ArchiveEntry::stored(index_data.freeze());
    let index_offset = write_local(&mut out, INDEX_NAME, &index_entry)?;
    written.push(Written {
        path: INDEX_NAME,
        method: METHOD_STORED,
        crc32: index_entry.crc32,
        compressed_size: index_entry.data.len() as u32,
        uncompressed_size: index_entry.uncompressed_size,
        offset: index_offset,
    });

    let cd_offset = u32::try_from(out.len()).map_err(|_| too_big())?;
    for w in &written {
        out.put_u32_le(CD_SIGNATURE);
        out.put_u16_le(version_needed(w.method)); // made by
        out.put_u16_le(version_needed(w.method));
        out.put_u16_le(0); // flags
        out.put_u16_le(w.method);
        out.put_u16_le(0); // time
        out.put_u16_le(0x21); // date
        out.put_u32_le(w.crc32);
        out.put_u32_le(w.compressed_size);
        out.put_u32_le(w.uncompressed_size);
        out.put_u16_le(w.path.len() as u16);
        out.put_u16_le(0); // extra field
        out.put_u16_le(0); // comment
        out.put_u16_le(0); // disk
        out.put_u16_le(0); // internal attributes
        out.put_u32_le(0); // external attributes
        out.put_u32_le(w.offset);
        out.put_slice(w.path.as_bytes());
    }
    let cd_size = u32::try_from(out.len()).map_err(|_| too_big())? - cd_offset;
    let count = u16::try_from(written.len()).map_err(|_| too_big())?;

    out.put_u32_le(EOCD_SIGNATURE);
    out.put_u16_le(0); // disk
    out.put_u16_le(0); // disk with the central directory
    out.put_u16_le(count);
    out.put_u16_le(count);
    out.put_u32_le(cd_size);
    out.put_u32_le(cd_offset);
    out.put_u16_le(0); // comment
    u32::try_from(out.len()).map_err(|_| too_big())?;
    Ok(out.freeze())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ResourceLoader, ResourceLoaderConfig};
    use iri_string::types::UriAbsoluteStr;

    fn zstd_entry(data: &[u8]) -> ArchiveEntry {
        let mut crc = flate2::Crc::new();
        crc.update(data);
        ArchiveEntry {
            compression_method: METHOD_ZSTD,
            crc32: crc.sum(),
            uncompressed_size: data.len() as u32,
            data: Bytes::from(zstd::encode_all(data, 3).unwrap()),
        }
    }

    #[tokio::test]
    async fn written_archives_read_back_through_their_index() {
        let a = zstd_entry(b"glTF model a, compressed as packages store it");
        let b = ArchiveEntry::stored(Bytes::from_static(b"glTF model b, stored"));
        let archive = write_3tz(&[
            ("models/Population/Building/a.glb", &a),
            ("models/Population/Building/b.glb", &b),
        ])
        .unwrap();

        let path = std::env::temp_dir().join(format!("porter-bundle-{}.3tz", std::process::id()));
        std::fs::write(&path, &archive).unwrap();
        let loader = ResourceLoader::new(ResourceLoaderConfig::default()).await;
        let read = |name: &str| {
            let uri = format!("file://{}/{name}", path.display());
            let loader = loader.clone();
            async move { loader.read_async(UriAbsoluteStr::new(&uri).unwrap()).await }
        };
        let read_a = read("models/Population/Building/a.glb").await;
        let read_b = read("models/Population/Building/b.glb").await;
        let missing = read("models/Population/Building/c.glb").await;
        std::fs::remove_file(&path).unwrap();

        assert_eq!(
            &read_a.unwrap()[..],
            b"glTF model a, compressed as packages store it"
        );
        assert_eq!(&read_b.unwrap()[..], b"glTF model b, stored");
        assert!(missing.unwrap_err().is_not_found());

        // An empty archive is still an archive
        let empty = write_3tz(&[]).unwrap();
        assert!(empty.ends_with(&[0, 0]) && empty.len() > 22);
    }
}
