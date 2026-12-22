//! The files of an Allure report, wherever they are.

#[cfg(unix)]
use super::directory;
use super::{
    form::Upload,
    invalid,
    spool::Slice,
    too_large,
    zip::{self, ZipError},
};
use crate::server::error::HttpError;
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
};

/// How many files an import may have.
pub const MAX_FILES: usize = 10_000;
/// The size of the files of an upload, and of one file.
const MAX_UPLOAD: u64 = 100 * MIB;
pub const MAX_FILE: u64 = 100 * MIB;
/// The size of all files of an archive or a directory.
const MAX_EXPANDED: u64 = 500 * MIB;
/// How many times smaller a file may be in an archive. Small files may be
/// smaller still, as they cannot do harm.
const MAX_RATIO: u64 = 250;
const SMALL: u64 = MIB;
const MIB: u64 = 1024 * 1024;

pub const RESULT: &str = "-result.json";
const CONTAINER: &str = "-container.json";

pub enum Content {
    Uploaded(Slice),
    Packed(Slice, zip::Entry),
    #[cfg(unix)]
    OnDisk(directory::File),
}

/// Why a file has no content.
#[derive(Debug)]
pub enum Unreadable {
    Damaged(&'static str),
    TooLarge,
    Io(io::Error),
}

impl From<io::Error> for Unreadable {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl Content {
    fn size(&self) -> u64 {
        match self {
            Self::Uploaded(content) => content.len(),
            Self::Packed(_, entry) => entry.size,
            #[cfg(unix)]
            Self::OnDisk(file) => file.size,
        }
    }
}

/// All files of a report were in one directory.
#[derive(Default)]
pub struct Report {
    files: BTreeMap<String, Content>,
    /// How many files are left out, because a later one has their name.
    pub hidden: usize,
}

impl Report {
    pub fn uploaded(files: Vec<Upload>) -> Result<Self, HttpError> {
        let size: u64 = files.iter().map(|file| file.content.len()).sum();
        if size > MAX_UPLOAD {
            return Err(too_large("Import files must not exceed 100 MiB in total"));
        }
        let count = files.len();
        let files = files
            .into_iter()
            .map(|file| (file.name, Content::Uploaded(file.content)));
        let files: BTreeMap<_, _> = files.collect();
        let hidden = count - files.len();
        Self { files, hidden }.with_results("upload")
    }

    pub fn archive(archive: &Slice) -> Result<Self, HttpError> {
        if archive.len() > MAX_UPLOAD {
            return Err(too_large("Import files must not exceed 100 MiB in total"));
        }
        let refused = |message: &str| {
            let status = axum::http::StatusCode::PAYLOAD_TOO_LARGE;
            HttpError::new(status, "IMPORT_ARCHIVE_TOO_LARGE", message.to_owned())
        };
        let damaged =
            |message: &'static str| HttpError::bad_request("IMPORT_ARCHIVE_INVALID", message);
        let entries = zip::entries(archive, MAX_FILES).map_err(|error| match error {
            ZipError::Invalid(message) => damaged(message),
            ZipError::TooManyFiles => refused("Archive contains too many files"),
            ZipError::Io(error) => HttpError::internal(error),
        })?;
        let mut size = 0_u64;
        for entry in &entries {
            size = size.saturating_add(entry.size);
            if entry.size > MAX_FILE {
                return Err(refused("Archive contains a file of more than 100 MiB"));
            }
            if entry.size > SMALL && entry.size / MAX_RATIO > entry.packed {
                return Err(refused(
                    "Archive contains a file that is compressed too much",
                ));
            }
        }
        if size > MAX_EXPANDED {
            return Err(refused("Archive expands beyond the 500 MiB limit"));
        }
        let mut directories: BTreeMap<String, Self> = BTreeMap::new();
        for entry in entries {
            let path = entry.name.replace('\\', "/");
            if !is_safe(&path) {
                return Err(damaged("Archive contains an unsafe path"));
            }
            let path = path.trim_start_matches("./");
            let (directory, name) = path.rsplit_once('/').unwrap_or(("", path));
            // macOS adds a second archive with the attributes of the files.
            if entry.link || directory.starts_with("__MACOSX") || name.starts_with("._") {
                continue;
            }
            let report = directories.entry(directory.to_owned()).or_default();
            let content = Content::Packed(archive.clone(), entry);
            let hidden = report.files.insert(name.to_owned(), content);
            report.hidden += usize::from(hidden.is_some());
        }
        let with_results: BTreeSet<String> = directories
            .iter()
            .filter(|(_, report)| report.results().next().is_some())
            .map(|(directory, _)| directory.clone())
            .collect();
        let chosen = match with_results.first() {
            Some(first) if first.is_empty() || with_results.len() == 1 => first.clone(),
            Some(_) => {
                return Err(invalid(
                    "The archive has results in several directories. Import each one on its own",
                ));
            }
            None => String::new(),
        };
        let report = directories.remove(&chosen).unwrap_or_default();
        report.with_results("archive")
    }

    /// The files of a directory of the server.
    pub fn directory(files: BTreeMap<String, Content>) -> Result<Self, HttpError> {
        // A sparse file can have any size.
        let sizes = files.values().map(Content::size);
        if sizes.fold(0, u64::saturating_add) > MAX_EXPANDED {
            return Err(too_large("The directory has more than 500 MiB of files"));
        }
        Self { files, hidden: 0 }.with_results("directory")
    }

    fn with_results(self, place: &str) -> Result<Self, HttpError> {
        if self.results().next().is_none() {
            return Err(invalid(format!(
                "No Allure *{RESULT} files found in the {place}"
            )));
        }
        Ok(self)
    }

    /// The names of the files with test results.
    pub fn results(&self) -> impl Iterator<Item = &str> {
        let names = self.files.keys().map(String::as_str);
        names.filter(|name| name.ends_with(RESULT))
    }

    /// The names of the files that results can refer to.
    pub fn attachments(&self) -> impl Iterator<Item = &str> {
        let names = self.files.keys().map(String::as_str);
        names.filter(|name| !name.ends_with(RESULT) && !name.ends_with(CONTAINER))
    }

    /// The size of a file, or `None` when the report does not have it.
    pub fn size(&self, name: &str) -> Option<u64> {
        self.files.get(name).map(Content::size)
    }

    /// Reads a file of the report into memory. It blocks.
    pub fn read(&self, name: &str, limit: u64) -> Result<Vec<u8>, Unreadable> {
        let content = self.files.get(name).ok_or(io::ErrorKind::NotFound);
        let content = content.map_err(io::Error::from)?;
        if content.size() > limit {
            return Err(Unreadable::TooLarge);
        }
        match content {
            Content::Uploaded(content) => Ok(content.bytes()?),
            Content::Packed(archive, entry) => {
                zip::read(archive, entry).map_err(|error| match error {
                    ZipError::Invalid(message) => Unreadable::Damaged(message),
                    ZipError::TooManyFiles => Unreadable::TooLarge,
                    ZipError::Io(error) => Unreadable::Io(error),
                })
            }
            #[cfg(unix)]
            Content::OnDisk(file) => file.read(limit)?.ok_or(Unreadable::TooLarge),
        }
    }
}

/// Nothing is written under this name, but such an archive is an attack or
/// broken, and its owner should know.
fn is_safe(path: &str) -> bool {
    !path.starts_with('/')
        && !path.contains('\0')
        && path.split('/').all(|step| step != "..")
        && path.as_bytes().get(1) != Some(&b':')
}

#[cfg(test)]
mod tests {
    use super::{
        super::zip::write::{self, File},
        *,
    };

    fn open(files: &[File<'_>]) -> Result<Report, String> {
        Report::archive(&Slice::of(&write::archive(files)))
            .map_err(|error| format!("{} {}", error.status.as_u16(), error.code))
    }

    fn names(paths: &[&str]) -> Result<Vec<String>, String> {
        let files: Vec<File<'_>> = paths.iter().map(|path| File::new(path, b"{}")).collect();
        Ok(open(&files)?.files.into_keys().collect())
    }

    #[test]
    fn the_results_can_be_in_a_directory_of_the_archive() {
        for prefix in [
            "",
            "./",
            "allure-results/",
            "allure-results\\",
            "target/site/allure-results/",
        ] {
            let paths = ["a-result.json", "a-attachment.txt"].map(|name| format!("{prefix}{name}"));
            let other = "__MACOSX/allure-results/._a-result.json";
            let found = names(&[&paths[0], &paths[1], other, "report/index.html"]).unwrap();
            assert_eq!(found, ["a-attachment.txt", "a-result.json"], "{prefix}");
        }
        assert_eq!(
            names(&["a-result.json", "old/b-result.json"]).unwrap(),
            ["a-result.json"]
        );
        for paths in [
            &["a/a-result.json", "b/b-result.json"][..],
            &["a.json"],
            &[],
        ] {
            assert_eq!(names(paths).unwrap_err(), "400 IMPORT_VALIDATION");
        }
    }

    #[test]
    fn unsafe_paths_and_links_do_not_get_in() {
        for path in [
            "../a-result.json",
            "x/../../a-attachment.txt",
            "..\\a-attachment.txt",
            "/etc/passwd",
            "\\\\host\\share\\a",
            "C:\\a-attachment.txt",
            "c:/a",
        ] {
            let refused = names(&["a-result.json", path]).unwrap_err();
            assert_eq!(refused, "400 IMPORT_ARCHIVE_INVALID", "{path}");
        }
        let link = File {
            mode: 0o120_777,
            ..File::new("a-attachment.txt", b"/etc/passwd")
        };
        let report = open(&[File::new("a-result.json", b"{}"), link]).unwrap();
        assert_eq!(report.files.len(), 1);
    }

    #[test]
    fn a_bomb_is_refused_before_it_is_inflated() {
        let result = || File::new("a-result.json", b"{}");
        let zeros = vec![0; 8 << 20];
        let refused = |files: &[File<'_>]| open(files).err();
        let bomb = File::new("b-attachment.bin", &zeros);
        let too_large = Some("413 IMPORT_ARCHIVE_TOO_LARGE".to_owned());
        assert_eq!(refused(&[result(), bomb]), too_large);
        // It lies about its size: the content is then damaged.
        let liar = File {
            size: Some(1000),
            ..File::new("b-attachment.bin", &zeros)
        };
        let report = open(&[result(), liar]).unwrap();
        let read = report.read("b-attachment.bin", MAX_FILE);
        assert!(matches!(read, Err(Unreadable::Damaged(_))));

        // Many files that are fine alone.
        let noise: Vec<u8> = (0_u32..1 << 18)
            .flat_map(|n| n.wrapping_mul(2_654_435_761).to_le_bytes())
            .collect();
        let large = |size: u32| File {
            size: Some(size),
            ..File::new("b", &noise)
        };
        assert_eq!(refused(&[result(), large(101 << 20)]), too_large);
        let several = |count| {
            let mut files = vec![result()];
            files.extend((0..count).map(|_| large(100 << 20)));
            refused(&files)
        };
        assert_eq!((several(4), several(5)), (None, too_large.clone()));

        let mut many: Vec<File<'_>> = (0..MAX_FILES).map(|_| File::new("b", b"")).collect();
        many.push(result());
        assert_eq!(refused(&many), too_large);
    }

    #[test]
    fn a_large_text_may_be_compressed_well() {
        let line = |n: u32| format!("2026-01-02T03:04:05 INFO step {n} of the synthetic test\n");
        let log: String = (0..40_000).map(line).collect();
        let files = [
            File::new("a-result.json", b"{}"),
            File::new("log.txt", log.as_bytes()),
        ];
        let report = open(&files).unwrap();
        assert_eq!(report.read("log.txt", MAX_FILE).unwrap(), log.as_bytes());
        assert!(matches!(
            report.read("log.txt", 1000),
            Err(Unreadable::TooLarge)
        ));
        assert!(matches!(report.read("x", 1000), Err(Unreadable::Io(_))));
        assert_eq!(report.attachments().collect::<Vec<_>>(), ["log.txt"]);
    }
}
