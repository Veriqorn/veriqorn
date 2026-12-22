//! The temporary copy of an upload.
//!
//! An upload goes to the disk as it arrives and is read from there in parts, so
//! its size costs no memory. No name from the client becomes a path.

use super::{busy, invalid, too_large};
use crate::server::error::HttpError;
use axum::{
    body::Body,
    http::{HeaderMap, StatusCode, header::CONTENT_LENGTH},
};
use http_body_util::BodyExt;
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    mem,
    path::Path,
    sync::Arc,
    time::Duration,
};
use tokio::{task::spawn_blocking, time::timeout};
use uuid::Uuid;

/// The largest body of a request, with everything around the files.
pub const MAX_REQUEST: u64 = 110 * 1024 * 1024;
/// How much arrives before it is written.
const BLOCK: usize = 1024 * 1024;
/// A client that is silent for so long has gone away.
const SILENCE: Duration = Duration::from_secs(60);

/// A part of a temporary file.
#[derive(Clone)]
pub struct Slice {
    file: Arc<File>,
    start: u64,
    len: u64,
}

/// Opens a file that has no name any more. It disappears with its last handle,
/// also when the server is killed.
fn nameless(directory: &Path) -> io::Result<File> {
    let path = directory.join(format!("veriqorn-upload-{}", Uuid::new_v4()));
    let mut options = OpenOptions::new();
    options.read(true).write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let file = options.open(&path)?;
    fs::remove_file(&path)?;
    Ok(file)
}

fn no_room(error: impl std::fmt::Display) -> HttpError {
    let refusal = busy("The server has no room for the upload. Try again later");
    eprintln!(
        "[{}] The temporary directory (BACKEND_TEMP_DIR) is not usable: {error}",
        refusal.correlation_id
    );
    refusal
}

/// Writes the body of a request to the temporary directory.
pub async fn receive(
    directory: &Path,
    headers: &HeaderMap,
    mut body: Body,
) -> Result<Slice, HttpError> {
    let announced = headers
        .get(CONTENT_LENGTH)
        .and_then(|length| length.to_str().ok()?.parse::<u64>().ok());
    let limit = || too_large("Import request must not exceed 110 MiB");
    if announced.is_some_and(|length| length > MAX_REQUEST) {
        return Err(limit());
    }
    let file = Arc::new(nameless(directory).map_err(no_room)?);
    let (mut len, mut pending) = (0, Vec::new());
    loop {
        let frame = timeout(SILENCE, body.frame()).await.map_err(|_| {
            HttpError::new(
                StatusCode::REQUEST_TIMEOUT,
                "IMPORT_TIMEOUT",
                "The upload has stopped",
            )
        })?;
        let data = match frame {
            Some(frame) => frame
                .map_err(|_| invalid("The request body could not be read"))?
                .into_data()
                .unwrap_or_default(),
            None => break,
        };
        len += data.len() as u64;
        if len > MAX_REQUEST {
            return Err(limit());
        }
        pending.extend_from_slice(&data);
        if pending.len() >= BLOCK {
            write(&file, mem::take(&mut pending)).await?;
        }
    }
    write(&file, pending).await?;
    Ok(Slice {
        file,
        start: 0,
        len,
    })
}

async fn write(file: &Arc<File>, block: Vec<u8>) -> Result<(), HttpError> {
    let file = file.clone();
    spawn_blocking(move || (&*file).write_all(&block))
        .await
        .map_err(HttpError::internal)?
        .map_err(no_room)
}

impl Slice {
    #[cfg(test)]
    pub fn of(content: &[u8]) -> Self {
        let file = nameless(&std::env::temp_dir()).unwrap();
        (&file).write_all(content).unwrap();
        Self {
            file: file.into(),
            start: 0,
            len: content.len() as u64,
        }
    }

    pub fn len(&self) -> u64 {
        self.len
    }

    /// A part of this part, or `None` when it goes beyond the end.
    pub fn part(&self, start: u64, len: u64) -> Option<Self> {
        (start.checked_add(len)? <= self.len).then(|| Self {
            file: self.file.clone(),
            start: self.start + start,
            len,
        })
    }

    pub fn reader(&self) -> SliceReader {
        SliceReader(self.clone())
    }

    /// The whole content. The caller knows that it is small enough.
    pub fn bytes(&self) -> io::Result<Vec<u8>> {
        let mut bytes = Vec::with_capacity(self.len.try_into().map_err(io::Error::other)?);
        self.reader().read_to_end(&mut bytes)?;
        Ok(bytes)
    }
}

/// Reads at its own place, so several can read one file at the same time.
pub struct SliceReader(Slice);

impl Read for SliceReader {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let Slice { file, start, len } = &mut self.0;
        let wanted = usize::try_from(*len).map_or(buffer.len(), |len| len.min(buffer.len()));
        let buffer = &mut buffer[..wanted];
        #[cfg(unix)]
        let read = std::os::unix::fs::FileExt::read_at(&**file, buffer, *start)?;
        #[cfg(windows)]
        let read = std::os::windows::fs::FileExt::seek_read(&**file, buffer, *start)?;
        *start += read as u64;
        *len -= read as u64;
        Ok(read)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Bytes;

    #[test]
    fn a_part_stays_within_its_file() {
        let file = Slice::of(b"0123456789");
        let part = file.part(2, 6).unwrap();
        assert_eq!(part.bytes().unwrap(), b"234567");
        assert_eq!(part.part(4, 2).unwrap().bytes().unwrap(), b"67");
        assert!(part.part(4, 3).is_none() && part.part(u64::MAX, 1).is_none());
        assert!(part.part(6, 0).unwrap().bytes().unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_upload_is_cut_off_at_the_limit_and_leaves_no_file() {
        let directory = std::env::temp_dir().join(format!("veriqorn-test-{}", Uuid::new_v4()));
        fs::create_dir(&directory).unwrap();
        let block = Bytes::from(vec![b'x'; BLOCK + 1]);
        let body = |blocks: usize| {
            let blocks = (0..blocks).map({
                let block = block.clone();
                move |_| Ok::<_, io::Error>(block.clone())
            });
            Body::from_stream(futures_util::stream::iter(blocks))
        };
        let none = HeaderMap::new();

        let stored = receive(&directory, &none, body(3)).await.unwrap();
        assert_eq!(stored.len(), 3 * block.len() as u64);
        assert!(stored.bytes().unwrap().iter().all(|byte| *byte == b'x'));
        assert_eq!(fs::read_dir(&directory).unwrap().count(), 0);

        // The body has no announced length.
        let refused = receive(&directory, &none, body(110)).await.err().unwrap();
        assert_eq!(
            (refused.status.as_u16(), refused.code),
            (413, "IMPORT_TOO_LARGE")
        );
        let announced = HeaderMap::from_iter([(CONTENT_LENGTH, (MAX_REQUEST + 1).into())]);
        let refused = receive(&directory, &announced, Body::empty()).await;
        assert_eq!(refused.err().unwrap().code, "IMPORT_TOO_LARGE");

        let missing = receive(&directory.join("missing"), &none, body(1)).await;
        assert_eq!(
            missing.err().unwrap().status,
            StatusCode::SERVICE_UNAVAILABLE
        );
        fs::remove_dir(directory).unwrap();
    }
}
