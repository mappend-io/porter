//! Whole folders: what's in one, and files read as streams rather than at once

use crate::error::Error;
use crate::s3_range_reader::s3_error;
use aws_sdk_s3::Client;
use bytes::Bytes;
use futures::stream::{self, BoxStream, StreamExt};
use metrics::counter;
use std::path::{Path, PathBuf};

/// How much of a local file a stream reads at a time
const FILE_CHUNK: u64 = 256 * 1024;

/// A file somewhere under a folder
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FolderFile {
    /// Its path under the folder, with `/` between its parts
    pub path: String,
    pub size: u64,
    /// When it last changed, in seconds since 1970
    pub modified: i64,
    /// What changes when the file does: an S3 object's ETag, or a local
    /// file's size and modification time
    pub version: String,
}

/// Every object whose key starts with `prefix`, by key. Keys that end in `/`
/// are folders' markers, not files.
pub(crate) async fn list_s3(
    client: &Client,
    bucket: &str,
    prefix: &str,
) -> Result<Vec<FolderFile>, Error> {
    let mut pages = client
        .list_objects_v2()
        .bucket(bucket)
        .prefix(prefix)
        .into_paginator()
        .send();
    let mut files = vec![];
    while let Some(page) = pages.next().await {
        let page = page.map_err(|e| s3_error("ListObjectsV2", bucket, prefix, e))?;
        for object in page.contents() {
            let Some(path) = object.key().and_then(|key| key.strip_prefix(prefix)) else {
                continue;
            };
            if path.is_empty() || path.ends_with('/') {
                continue;
            }
            files.push(FolderFile {
                path: path.to_string(),
                size: object.size().unwrap_or(0).max(0) as u64,
                modified: object.last_modified().map_or(0, |at| at.secs()),
                version: object.e_tag().unwrap_or_default().to_string(),
            });
        }
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(files)
}

/// Every file under a local folder, by path: none if there's no such folder.
/// Links to files are followed, links to folders aren't, so a loop of them
/// can't go on forever.
pub(crate) async fn list_local(folder: PathBuf) -> Result<Vec<FolderFile>, Error> {
    tokio::task::spawn_blocking(move || {
        let mut files = vec![];
        let mut folders = vec![(folder, String::new())];
        while let Some((dir, under)) = folders.pop() {
            let entries = match std::fs::read_dir(&dir) {
                Ok(entries) => entries,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(Error::Io(e)),
            };
            for entry in entries {
                let entry = entry?;
                let name = entry.file_name().to_string_lossy().to_string();
                let path = format!("{under}{name}");
                if entry.file_type()?.is_dir() {
                    folders.push((entry.path(), format!("{path}/")));
                    continue;
                }
                let metadata = match std::fs::metadata(entry.path()) {
                    Ok(metadata) if metadata.is_file() => metadata,
                    // A link to nothing, or to a folder
                    _ => continue,
                };
                let modified = modified(&metadata);
                files.push(FolderFile {
                    path,
                    size: metadata.len(),
                    modified: modified.as_secs() as i64,
                    version: local_version(&metadata),
                });
            }
        }
        files.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(files)
    })
    .await
    .map_err(|e| Error::Io(std::io::Error::other(e)))?
}

/// `len` bytes of an S3 object from `offset`, as they arrive. With its
/// `version`, its ETag, only if it's still that version.
pub(crate) async fn stream_s3(
    client: &Client,
    bucket: &str,
    key: &str,
    version: Option<&str>,
    offset: u64,
    len: u64,
) -> Result<BoxStream<'static, Result<Bytes, Error>>, Error> {
    if len == 0 {
        return Ok(stream::empty().boxed());
    }
    let response = client
        .get_object()
        .bucket(bucket)
        .key(key)
        .range(format!("bytes={offset}-{}", offset + len - 1))
        .set_if_match(version.map(str::to_string))
        .send()
        .await
        .map_err(|e| s3_error("GetObject", bucket, key, e))?;
    counter!("porter_s3_range_reads_total").increment(1);
    let chunks = stream::unfold(response.body, |mut body| async move {
        let chunk = body.next().await?;
        let chunk = chunk.map_err(|e| {
            Error::Io(std::io::Error::other(format!(
                "Failed to stream S3 body: {e}"
            )))
        });
        if let Ok(chunk) = &chunk {
            counter!("porter_s3_range_read_bytes_total").increment(chunk.len() as u64);
        }
        Some((chunk, body))
    });
    Ok(chunks.boxed())
}

/// `len` bytes of a local file from `offset`, a chunk at a time. With its
/// `version`, as a listing gave it, only if it's still that version.
pub(crate) async fn stream_local(
    path: PathBuf,
    version: Option<String>,
    offset: u64,
    len: u64,
) -> Result<BoxStream<'static, Result<Bytes, Error>>, Error> {
    let file = tokio::task::spawn_blocking(move || {
        let file = open(&path)?;
        match version {
            Some(version) if local_version(&file.metadata()?) != version => Err(Error::Io(
                std::io::Error::other(format!("{} changed since it was listed", path.display())),
            )),
            _ => Ok(file),
        }
    })
    .await
    .map_err(|e| Error::Io(std::io::Error::other(e)))??;
    let file = std::sync::Arc::new(file);
    let chunks = stream::unfold((offset, offset + len), move |(at, end)| {
        let file = file.clone();
        async move {
            if at >= end {
                return None;
            }
            let want = (end - at).min(FILE_CHUNK) as usize;
            let read = tokio::task::spawn_blocking(move || read_at(&file, at, want)).await;
            let chunk = read
                .map_err(|e| Error::Io(std::io::Error::other(e)))
                .and_then(|chunk| chunk);
            match chunk {
                Ok(chunk) if chunk.is_empty() => Some((
                    Err(Error::Io(std::io::ErrorKind::UnexpectedEof.into())),
                    (end, end),
                )),
                Ok(chunk) => {
                    let next = at + chunk.len() as u64;
                    Some((Ok(chunk), (next, end)))
                }
                Err(e) => Some((Err(e), (end, end))),
            }
        }
    });
    Ok(chunks.boxed())
}

fn modified(metadata: &std::fs::Metadata) -> std::time::Duration {
    metadata
        .modified()
        .ok()
        .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
        .unwrap_or_default()
}

/// What changes when a local file does: its size and when it last changed
fn local_version(metadata: &std::fs::Metadata) -> String {
    format!("{}-{}", metadata.len(), modified(metadata).as_nanos())
}

fn open(path: &Path) -> Result<std::fs::File, Error> {
    std::fs::File::open(path).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => Error::NotFound(format!("{}: {e}", path.display())),
        _ => Error::Io(e),
    })
}

fn read_at(file: &std::fs::File, at: u64, want: usize) -> Result<Bytes, Error> {
    #[cfg(unix)]
    use std::os::unix::fs::FileExt;
    let mut buffer = vec![0; want];
    #[cfg(unix)]
    let read = file.read_at(&mut buffer, at)?;
    #[cfg(windows)]
    let read = std::os::windows::fs::FileExt::seek_read(file, &mut buffer, at)?;
    buffer.truncate(read);
    Ok(Bytes::from(buffer))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("resource-io-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[tokio::test]
    async fn local_folders_are_listed_whole_and_in_order() {
        let dir = scratch("list");
        std::fs::create_dir_all(dir.join("b/deeper")).unwrap();
        std::fs::create_dir_all(dir.join("empty")).unwrap();
        std::fs::write(dir.join("a.json"), b"{}").unwrap();
        std::fs::write(dir.join("b/deeper/c.3tz"), vec![7; 1000]).unwrap();
        std::fs::write(dir.join("b/zero"), b"").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&dir, dir.join("b/loop")).unwrap();

        let files = list_local(dir.clone()).await.unwrap();
        let listed: Vec<_> = files.iter().map(|f| (f.path.as_str(), f.size)).collect();
        assert_eq!(
            listed,
            [("a.json", 2), ("b/deeper/c.3tz", 1000), ("b/zero", 0)]
        );
        assert!(
            files
                .iter()
                .all(|f| f.modified > 1_600_000_000 && !f.version.is_empty())
        );
        // No folder, no files
        assert!(list_local(dir.join("missing")).await.unwrap().is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn local_files_stream_the_range_asked_for() {
        let dir = scratch("stream");
        let content: Vec<u8> = (0..700_000u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(dir.join("file"), &content).unwrap();
        let read = |offset: u64, len: u64| {
            let path = dir.join("file");
            async move {
                let chunks: Vec<_> = stream_local(path, None, offset, len)
                    .await
                    .unwrap()
                    .collect()
                    .await;
                let chunks: Result<Vec<Bytes>, _> = chunks.into_iter().collect();
                chunks.map(|chunks| chunks.concat())
            }
        };
        assert_eq!(read(0, 700_000).await.unwrap(), content);
        assert_eq!(
            read(123_456, 300_000).await.unwrap(),
            content[123_456..423_456]
        );
        assert_eq!(read(5, 0).await.unwrap(), b"");
        // Past its end: an error, not a short read taken for the whole
        assert!(read(699_990, 20).await.is_err());
        assert!(stream_local(dir.join("missing"), None, 0, 1).await.is_err());
        // Only the version it was listed at, where that's given
        let listed = list_local(dir.clone()).await.unwrap();
        let version = Some(listed[0].version.clone());
        assert!(
            stream_local(dir.join("file"), version.clone(), 0, 1)
                .await
                .is_ok()
        );
        std::fs::write(dir.join("file"), &content[..10]).unwrap();
        assert!(stream_local(dir.join("file"), version, 0, 1).await.is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
