//! A directory of the server with a report.
//!
//! Off unless `ALLURE_IMPORT_ROOT` names the directory that has the reports. A
//! CI job may be able to write there, so its content is not trusted either: no
//! link is followed below the root, and only regular files are read.

use super::report::Content;
#[cfg(unix)]
use super::{invalid, too_large};
use crate::server::error::HttpError;
use std::{collections::BTreeMap, path::Path};

pub fn off() -> HttpError {
    HttpError::forbidden(
        "IMPORT_PATH_DISABLED",
        "Imports from a directory of the server are off. Upload the files, or set ALLURE_IMPORT_ROOT",
    )
}

/// The names that lead from the root to the directory.
#[cfg_attr(not(unix), expect(dead_code, reason = "only Unix can open it safely"))]
fn steps(root: &Path, requested: &str) -> Result<Vec<String>, HttpError> {
    let outside = || {
        HttpError::bad_request(
            "INVALID_PATH",
            "Directory path must stay within the import root",
        )
    };
    let relative = if requested.starts_with('/') {
        let rest = root.to_str().and_then(|root| {
            let rest = requested.strip_prefix(root.trim_end_matches('/'))?;
            (rest.is_empty() || rest.starts_with('/')).then_some(rest)
        });
        rest.ok_or_else(outside)?
    } else {
        requested
    };
    let mut steps = Vec::new();
    for step in relative.split('/') {
        match step {
            "" | "." => {}
            ".." => return Err(outside()),
            step if step.contains('\0') => return Err(outside()),
            step => steps.push(step.to_owned()),
        }
    }
    Ok(steps)
}

#[cfg(not(unix))]
pub fn list(_: &Path, _: &str, _: usize) -> Result<BTreeMap<String, Content>, HttpError> {
    Err(off())
}

#[cfg(unix)]
pub use unix::{File, list};

#[cfg(unix)]
mod unix {
    use super::*;
    use rustix::{
        fd::OwnedFd,
        fs::{AtFlags, Dir, FileType, Mode, OFlags, fstat, open, openat, statat},
        io::Errno,
    };
    use std::{
        fs,
        io::{self, Read},
        sync::Arc,
    };

    const DIRECTORY: OFlags = OFlags::RDONLY
        .union(OFlags::DIRECTORY)
        .union(OFlags::CLOEXEC);
    /// A pipe without a writer would block the server without `NONBLOCK`.
    const FILE: OFlags = OFlags::RDONLY
        .union(OFlags::NOFOLLOW)
        .union(OFlags::NONBLOCK)
        .union(OFlags::CLOEXEC);

    /// A file of an open directory. Its name can lead nowhere else, whatever
    /// happens to the directory in the meantime.
    pub struct File {
        directory: Arc<OwnedFd>,
        name: String,
        pub size: u64,
    }

    impl File {
        /// `None` when the file has grown or is not a regular one any more.
        pub fn read(&self, limit: u64) -> io::Result<Option<Vec<u8>>> {
            let file = openat(&*self.directory, &*self.name, FILE, Mode::empty())?;
            if FileType::from_raw_mode(fstat(&file)?.st_mode) != FileType::RegularFile {
                return Ok(None);
            }
            let mut content = Vec::new();
            fs::File::from(file)
                .take(limit.saturating_add(1))
                .read_to_end(&mut content)?;
            Ok((content.len() as u64 <= limit).then_some(content))
        }
    }

    pub fn list(
        root: &Path,
        requested: &str,
        max_files: usize,
    ) -> Result<BTreeMap<String, Content>, HttpError> {
        let steps = steps(root, requested)?;
        let mut directory = open(root, DIRECTORY, Mode::empty()).map_err(|error| {
            HttpError::internal(format!("ALLURE_IMPORT_ROOT cannot be opened: {error}"))
        })?;
        let failed = |error: Errno| match error {
            // The last two are links.
            Errno::NOENT | Errno::NOTDIR | Errno::LOOP | Errno::NAMETOOLONG => {
                invalid(format!("Directory not found: {requested}"))
            }
            error => HttpError::internal(format!("an import directory is not readable: {error}")),
        };
        for step in steps {
            let flags = DIRECTORY | OFlags::NOFOLLOW;
            directory = openat(&directory, step, flags, Mode::empty()).map_err(failed)?;
        }
        let directory = Arc::new(directory);
        let mut files = BTreeMap::new();
        for entry in Dir::read_from(&*directory).map_err(failed)? {
            let entry = entry.map_err(failed)?;
            let Ok(name) = entry.file_name().to_str() else {
                continue;
            };
            let Ok(found) = statat(&*directory, name, AtFlags::SYMLINK_NOFOLLOW) else {
                continue;
            };
            if FileType::from_raw_mode(found.st_mode) != FileType::RegularFile {
                continue;
            }
            if files.len() == max_files {
                return Err(too_large(format!(
                    "The directory has more than {max_files} files"
                )));
            }
            let file = File {
                directory: directory.clone(),
                name: name.to_owned(),
                size: found.st_size.try_into().unwrap_or_default(),
            };
            files.insert(name.to_owned(), Content::OnDisk(file));
        }
        Ok(files)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink, path::PathBuf};

    struct Root(PathBuf);

    impl Root {
        fn new() -> Self {
            let path = format!("veriqorn-test-{}", uuid::Uuid::new_v4());
            let root = std::env::temp_dir().join(path);
            fs::create_dir_all(root.join("reports/run/nested")).unwrap();
            fs::create_dir_all(root.join("secret")).unwrap();
            fs::write(root.join("secret/token"), "secret").unwrap();
            fs::write(root.join("reports/run/a-result.json"), "{}").unwrap();
            Self(root)
        }

        fn list(&self, requested: &str) -> Result<BTreeMap<String, Content>, String> {
            list(&self.0.join("reports"), requested, 3)
                .map_err(|error| format!("{} {}", error.status.as_u16(), error.code))
        }
    }

    impl Drop for Root {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[test]
    fn only_directories_below_the_root_open() {
        let root = Root::new();
        let reports = root.0.join("reports");
        let reports = reports.to_str().unwrap();
        for requested in [
            "run",
            "./run/",
            "/run",
            &format!("{reports}/run"),
            &format!("{reports}//run/."),
        ] {
            let found = root.list(requested);
            if requested == "/run" {
                assert_eq!(found.err().as_deref(), Some("400 INVALID_PATH"));
            } else {
                let found = found.unwrap();
                assert_eq!(found.keys().collect::<Vec<_>>(), ["a-result.json"]);
            }
        }
        assert!(root.list(reports).unwrap().is_empty());
        for outside in [
            "..",
            "../secret",
            "run/../../secret",
            "/",
            "/etc",
            &format!("{reports}/../secret"),
            &format!("{reports}-other"),
            "run\0",
        ] {
            assert_eq!(
                root.list(outside).err().unwrap(),
                "400 INVALID_PATH",
                "{outside}"
            );
        }
        for missing in ["missing", "run/a-result.json", &"x".repeat(300)] {
            assert_eq!(root.list(missing).err().unwrap(), "400 IMPORT_VALIDATION");
        }
    }

    #[test]
    fn links_and_special_files_are_not_followed() {
        let root = Root::new();
        let reports = root.0.join("reports");
        let secret = root.0.join("secret");
        symlink(&secret, reports.join("linked")).unwrap();
        symlink("run", reports.join("inner")).unwrap();
        for link in ["linked", "inner", "inner/nested"] {
            assert_eq!(
                root.list(link).err().unwrap(),
                "400 IMPORT_VALIDATION",
                "{link}"
            );
        }

        symlink(secret.join("token"), reports.join("run/b-attachment.txt")).unwrap();
        let pipe = reports.join("run/pipe");
        rustix::fs::mknodat(
            rustix::fs::CWD,
            &pipe,
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR,
            0,
        )
        .unwrap();
        let files = root.list("run").unwrap();
        assert_eq!(files.keys().collect::<Vec<_>>(), ["a-result.json"]);

        // A file that becomes a link or a pipe after it was listed.
        let Content::OnDisk(file) = &files["a-result.json"] else {
            panic!("not on the disk");
        };
        assert_eq!(file.read(2).unwrap().unwrap(), b"{}");
        assert!(file.read(1).unwrap().is_none());
        let path = reports.join("run/a-result.json");
        fs::remove_file(&path).unwrap();
        symlink(secret.join("token"), &path).unwrap();
        assert!(file.read(100).is_err());
        fs::remove_file(&path).unwrap();
        fs::rename(&pipe, &path).unwrap();
        assert!(file.read(100).unwrap().is_none());
    }

    #[test]
    fn a_directory_has_a_limit() {
        let root = Root::new();
        for name in ["b", "c", "d"] {
            fs::write(root.0.join("reports/run").join(name), "").unwrap();
        }
        assert_eq!(root.list("run").err().unwrap(), "413 IMPORT_TOO_LARGE");
    }
}
