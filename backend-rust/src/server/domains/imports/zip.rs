//! Reads ZIP archives that nobody vouches for.
//!
//! Nothing is unpacked to the disk: a file is inflated into memory when it is
//! needed. The list of files is refused before it is read when it is too long,
//! and no file gives more bytes than the list says, so the limits on the listed
//! sizes hold for what is really inflated.

use super::spool::Slice;
use flate2::{Crc, bufread::DeflateDecoder};
use std::io::{self, BufReader, Read};

/// The longest list of files, in bytes.
const MAX_LIST: u64 = 16 * 1024 * 1024;
const END: &[u8] = b"PK\x05\x06";
const END_LEN: usize = 22;
const END_64: &[u8] = b"PK\x06\x06";
const LOCATOR_64: &[u8] = b"PK\x06\x07";
const LISTED: &[u8] = b"PK\x01\x02";
const LISTED_LEN: usize = 46;
const LOCAL: &[u8] = b"PK\x03\x04";
const LOCAL_LEN: u64 = 30;

#[derive(Debug)]
pub enum ZipError {
    /// The archive is damaged, or uses something that the server does not know.
    Invalid(&'static str),
    TooManyFiles,
    Io(io::Error),
}

impl From<io::Error> for ZipError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

const DAMAGED: ZipError = ZipError::Invalid("The ZIP archive is damaged");

/// A file, as the list at the end of the archive describes it.
#[derive(Clone, Debug)]
pub struct Entry {
    /// Not checked, and with the separators of the archive.
    pub name: String,
    /// The size of the content.
    pub size: u64,
    /// The size in the archive.
    pub packed: u64,
    pub link: bool,
    flags: u16,
    method: u16,
    crc: u32,
    header: u64,
}

fn number(bytes: &[u8], at: usize, len: usize) -> Result<u64, ZipError> {
    let bytes = bytes.get(at..at + len).ok_or(DAMAGED)?;
    Ok(bytes
        .iter()
        .rev()
        .fold(0, |number, byte| number << 8 | u64::from(*byte)))
}

fn piece(archive: &Slice, start: u64, len: u64) -> Result<Vec<u8>, ZipError> {
    Ok(archive.part(start, len).ok_or(DAMAGED)?.bytes()?)
}

/// Lists the archive. Directories are left out, but count.
pub fn entries(archive: &Slice, max_files: usize) -> Result<Vec<Entry>, ZipError> {
    let (count, start, len) = find_list(archive)?;
    if count > max_files as u64 || len > MAX_LIST {
        return Err(ZipError::TooManyFiles);
    }
    let list = piece(archive, start, len)?;
    let mut entries = Vec::new();
    let mut at = 0;
    for _ in 0..count {
        let entry = &list[at..];
        if !entry.starts_with(LISTED) || entry.len() < LISTED_LEN {
            return Err(DAMAGED);
        }
        let short = |at| number(entry, at, 2);
        let long = |at| number(entry, at, 4);
        let extra = LISTED_LEN + short(28)? as usize;
        let comment = extra + short(30)? as usize;
        let end = comment + short(32)? as usize;
        if end > entry.len() {
            return Err(DAMAGED);
        }
        let name = String::from_utf8_lossy(&entry[LISTED_LEN..extra]).into_owned();
        let mut wide = wide_numbers(&entry[extra..comment]);
        let mut wide = |value: u64| match value {
            0xffff_ffff => wide.next().ok_or(DAMAGED),
            value => Ok(value),
        };
        // The wide numbers come in this order.
        let size = wide(long(24)?)?;
        let packed = wide(long(20)?)?;
        let header = wide(long(42)?)?;
        at += end;
        if name.ends_with(['/', '\\']) {
            continue;
        }
        let made_on_unix = short(4)? >> 8 == 3;
        entries.push(Entry {
            name,
            size,
            packed,
            link: made_on_unix && long(38)? >> 28 == 0o12,
            flags: short(8)? as u16,
            method: short(10)? as u16,
            crc: long(16)? as u32,
            header,
        });
    }
    Ok(entries)
}

/// The number of files, the place of the list and its length.
fn find_list(archive: &Slice) -> Result<(u64, u64, u64), ZipError> {
    let tail_len = archive.len().min(END_LEN as u64 + 0xffff);
    let tail_start = archive.len() - tail_len;
    let tail = piece(archive, tail_start, tail_len)?;
    let at = (0..tail.len().saturating_sub(END_LEN - 1))
        .rev()
        .find(|at| {
            let end = &tail[*at..];
            let comment = number(end, 20, 2).unwrap_or(u64::MAX);
            end.starts_with(END) && comment <= (end.len() - END_LEN) as u64
        })
        .ok_or(ZipError::Invalid("The file is not a ZIP archive"))?;
    let end = &tail[at..];
    let (count, len, start) = (
        number(end, 10, 2)?,
        number(end, 12, 4)?,
        number(end, 16, 4)?,
    );
    if count != 0xffff && len != 0xffff_ffff && start != 0xffff_ffff {
        if number(end, 4, 2)? != 0 || number(end, 6, 2)? != 0 {
            return Err(ZipError::Invalid("The ZIP archive has several parts"));
        }
        return Ok((count, start, len));
    }
    let end = tail_start + at as u64;
    let locator = piece(archive, end.checked_sub(20).ok_or(DAMAGED)?, 20)?;
    if !locator.starts_with(LOCATOR_64) {
        // Exactly 65535 files need no wide numbers.
        return Ok((count, start, len));
    }
    let end = piece(archive, number(&locator, 8, 8)?, 56)?;
    if !end.starts_with(END_64) {
        return Err(DAMAGED);
    }
    Ok((
        number(&end, 32, 8)?,
        number(&end, 48, 8)?,
        number(&end, 40, 8)?,
    ))
}

/// The numbers of more than 32 bits in the extra field of an entry.
fn wide_numbers(mut extra: &[u8]) -> impl Iterator<Item = u64> {
    let mut found: &[u8] = &[];
    while let (Ok(id), Ok(len)) = (number(extra, 0, 2), number(extra, 2, 2)) {
        let Some(field) = extra.get(4..4 + len as usize) else {
            break;
        };
        if id == 1 {
            found = field;
            break;
        }
        extra = &extra[4 + field.len()..];
    }
    let (numbers, _) = found.as_chunks();
    numbers.iter().map(|bytes| u64::from_le_bytes(*bytes))
}

/// Inflates a file. The caller has checked its size.
pub fn read(archive: &Slice, entry: &Entry) -> Result<Vec<u8>, ZipError> {
    if entry.flags & 1 != 0 {
        return Err(ZipError::Invalid("the file is encrypted"));
    }
    let head = piece(archive, entry.header, LOCAL_LEN)?;
    if !head.starts_with(LOCAL) {
        return Err(DAMAGED);
    }
    // The names and sizes here can differ from the list, which counts.
    let start = entry.header + LOCAL_LEN + number(&head, 26, 2)? + number(&head, 28, 2)?;
    let packed = archive.part(start, entry.packed).ok_or(DAMAGED)?;
    let content = match entry.method {
        0 if entry.packed == entry.size => packed.bytes()?,
        8 => {
            let mut content = Vec::new();
            DeflateDecoder::new(BufReader::new(packed.reader()))
                .take(entry.size + 1)
                .read_to_end(&mut content)
                .map_err(|error| match error.kind() {
                    io::ErrorKind::InvalidInput
                    | io::ErrorKind::InvalidData
                    | io::ErrorKind::UnexpectedEof => DAMAGED,
                    _ => error.into(),
                })?;
            content
        }
        0 => return Err(DAMAGED),
        _ => {
            return Err(ZipError::Invalid(
                "the file is compressed in an unknown way",
            ));
        }
    };
    let mut crc = Crc::new();
    crc.update(&content);
    if content.len() as u64 != entry.size || crc.sum() != entry.crc {
        return Err(DAMAGED);
    }
    Ok(content)
}

/// Writes archives for tests, also ones that lie.
#[cfg(test)]
pub mod write {
    use flate2::{Compression, Crc, write::DeflateEncoder};
    use std::io::Write;

    pub struct File<'a> {
        pub name: &'a str,
        pub content: &'a [u8],
        pub packed: bool,
        /// The size that the archive claims, if it is not the right one.
        pub size: Option<u32>,
        /// The rights and the kind of a file on Unix.
        pub mode: u32,
        pub flags: u16,
        pub wide: bool,
    }

    impl<'a> File<'a> {
        pub fn new(name: &'a str, content: &'a [u8]) -> Self {
            Self {
                name,
                content,
                packed: true,
                size: None,
                mode: 0o100_644,
                flags: 0,
                wide: false,
            }
        }
    }

    pub fn archive(files: &[File<'_>]) -> Vec<u8> {
        let (mut archive, mut list) = (Vec::new(), Vec::new());
        for file in files {
            let content = if file.packed {
                let mut encoder = DeflateEncoder::new(Vec::new(), Compression::best());
                encoder.write_all(file.content).unwrap();
                encoder.finish().unwrap()
            } else {
                file.content.to_vec()
            };
            let mut crc = Crc::new();
            crc.update(file.content);
            let size = file.size.unwrap_or(file.content.len() as u32);
            let mut common = Vec::new();
            common.extend(20_u16.to_le_bytes());
            common.extend(file.flags.to_le_bytes());
            common.extend((if file.packed { 8_u16 } else { 0 }).to_le_bytes());
            common.extend([0; 4]);
            common.extend(crc.sum().to_le_bytes());
            let offset = archive.len() as u32;
            let name_len = (file.name.len() as u16).to_le_bytes();

            archive.extend(b"PK\x03\x04");
            archive.extend(&common);
            archive.extend((content.len() as u32).to_le_bytes());
            archive.extend(size.to_le_bytes());
            archive.extend(name_len);
            archive.extend([0; 2]);
            archive.extend(file.name.as_bytes());
            archive.extend(&content);

            let mut extra = Vec::new();
            list.extend(b"PK\x01\x02");
            list.extend(0x0314_u16.to_le_bytes());
            list.extend(&common);
            if file.wide {
                list.extend([0xff; 8]);
                extra.extend([0x55, 0x54, 1, 0, 9, 1, 0, 24, 0]);
                extra.extend(u64::from(size).to_le_bytes());
                extra.extend((content.len() as u64).to_le_bytes());
                extra.extend(u64::from(offset).to_le_bytes());
            } else {
                list.extend((content.len() as u32).to_le_bytes());
                list.extend(size.to_le_bytes());
            }
            list.extend(name_len);
            list.extend((extra.len() as u16).to_le_bytes());
            list.extend([0; 6]);
            list.extend((file.mode << 16).to_le_bytes());
            list.extend(if file.wide {
                [0xff; 4]
            } else {
                offset.to_le_bytes()
            });
            list.extend(file.name.as_bytes());
            list.extend(extra);
        }
        let start = archive.len();
        archive.extend(&list);
        archive.extend(end(files.len() as u16, list.len() as u32, start as u32));
        archive
    }

    pub fn end(count: u16, len: u32, start: u32) -> Vec<u8> {
        let mut end = b"PK\x05\x06\0\0\0\0".to_vec();
        end.extend(count.to_le_bytes());
        end.extend(count.to_le_bytes());
        end.extend(len.to_le_bytes());
        end.extend(start.to_le_bytes());
        end.extend([0; 2]);
        end
    }
}

#[cfg(test)]
mod tests {
    use super::{
        write::{File, archive, end},
        *,
    };

    fn message(result: Result<impl std::fmt::Debug, ZipError>) -> &'static str {
        match result.unwrap_err() {
            ZipError::Invalid(message) => message,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn files_come_back_as_they_were() {
        let text = b"synthetic ".repeat(1000);
        let bytes = archive(&[
            File::new("a/", b""),
            File::new("a/я.txt", &text),
            File {
                packed: false,
                ..File::new("b", b"plain")
            },
            File {
                wide: true,
                ..File::new("c", b"wide")
            },
            File {
                mode: 0o120_777,
                ..File::new("link", b"/etc/passwd")
            },
            File::new("empty", b""),
        ]);
        // Something can stand behind the end.
        for rest in ["", "comment"] {
            let archive = Slice::of(&[&bytes[..], rest.as_bytes()].concat());
            let entries = entries(&archive, 6).unwrap();
            let names: Vec<&str> = entries.iter().map(|entry| &*entry.name).collect();
            assert_eq!(names, ["a/я.txt", "b", "c", "link", "empty"]);
            let content = |index: usize| read(&archive, &entries[index]).unwrap();
            assert_eq!(content(0), text);
            assert_eq!(
                [content(1), content(2)],
                [b"plain".to_vec(), b"wide".to_vec()]
            );
            assert!(content(4).is_empty());
            let links: Vec<bool> = entries.iter().map(|entry| entry.link).collect();
            assert_eq!(links, [false, false, false, true, false]);
        }
        let result = entries(&Slice::of(&bytes), 5);
        assert!(matches!(result, Err(ZipError::TooManyFiles)));
    }

    #[test]
    fn a_large_archive_has_wide_numbers_at_its_end() {
        let mut bytes = archive(&[File::new("a", b"text")]);
        let list_end = bytes.len() - END_LEN;
        let start = bytes.windows(4).position(|w| w == LISTED).unwrap();
        bytes.truncate(list_end);
        let mut wide = END_64.to_vec();
        wide.extend([0; 28]);
        for number in [1, list_end - start, start] {
            wide.extend((number as u64).to_le_bytes());
        }
        bytes.extend(wide);
        bytes.extend(LOCATOR_64);
        bytes.extend([0; 4]);
        bytes.extend((list_end as u64).to_le_bytes());
        bytes.extend([1, 0, 0, 0]);
        bytes.extend(end(u16::MAX, u32::MAX, u32::MAX));
        let archive = Slice::of(&bytes);
        let entries = entries(&archive, 1).unwrap();
        assert_eq!(read(&archive, &entries[0]).unwrap(), b"text");
    }

    #[test]
    fn a_file_never_gives_more_than_the_list_says() {
        let zeros = vec![0; 1 << 20];
        for claimed in [0, 1000, (1 << 20) - 1, (1 << 20) + 1] {
            let bytes = archive(&[File {
                size: Some(claimed),
                ..File::new("bomb", &zeros)
            }]);
            let archive = Slice::of(&bytes);
            let entry = &entries(&archive, 1).unwrap()[0];
            assert_eq!(message(read(&archive, entry)), "The ZIP archive is damaged");
        }
    }

    #[test]
    fn damaged_archives_are_refused() {
        assert_eq!(
            message(entries(&Slice::of(b"{}"), 9)),
            "The file is not a ZIP archive"
        );
        assert_eq!(
            message(entries(&Slice::of(b""), 9)),
            "The file is not a ZIP archive"
        );
        // A list that is not there, and one with more files than it has.
        for (count, len, start) in [(1, 46, 9000), (1, 0, 0), (3, 22, 0), (0xffff, 9, 9)] {
            assert!(entries(&Slice::of(&end(count, len, start)), 70_000).is_err());
        }
        let bytes = archive(&[File::new("a-result.json", b"{\"name\": \"synthetic\"}")]);
        // No change of one byte may cause a panic, and none may go unnoticed in
        // the content.
        for at in 0..bytes.len() {
            for change in [1, 0x80, 0xff] {
                let mut damaged = bytes.clone();
                damaged[at] ^= change;
                let archive = Slice::of(&damaged);
                for entry in entries(&archive, 9).unwrap_or_default() {
                    if let Ok(content) = read(&archive, &entry) {
                        assert_eq!(content, b"{\"name\": \"synthetic\"}");
                    }
                }
            }
        }
        for length in 0..bytes.len() {
            assert!(
                entries(&Slice::of(&bytes[..length]), 9).is_err(),
                "{length}"
            );
        }
        let bytes = archive(&[File {
            flags: 1,
            ..File::new("a", b"x")
        }]);
        let archive = Slice::of(&bytes);
        let entry = &entries(&archive, 1).unwrap()[0];
        assert_eq!(message(read(&archive, entry)), "the file is encrypted");
    }
}
