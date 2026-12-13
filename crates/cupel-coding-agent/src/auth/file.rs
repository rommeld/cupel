use std::fs::{DirBuilder, File};
use std::io::{self, Read as _, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _};
use std::path::Path;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rustix::fs::{self, AtFlags, Mode, OFlags};

use crate::auth::auth_path;
use crate::auth::document::Document;
use crate::settings::SaveError;

const FILE: &str = "auth.json";
const PRIVATE: Mode = Mode::RUSR.union(Mode::WUSR);
const LIMIT: u64 = 4 * 1024 * 1024;

pub(crate) enum Create {
    Never,
    IfMissing,
}

pub(super) enum ReadMode {
    Provider,
    Mcp,
}

pub(crate) struct Directory<'home> {
    home: &'home Path,
    fd: File,
}

pub(super) struct Update<'directory, 'home> {
    directory: &'directory Directory<'home>,
    _lock: File,
}

impl Update<'_, '_> {
    pub(super) fn commit(&self, document: &Document) -> Result<(), SaveError> {
        self.directory.replace_json(FILE, document)
    }
}

impl<'home> Directory<'home> {
    pub(crate) fn open(home: &'home Path, create: Create) -> Result<Option<Self>, SaveError> {
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let fd = match fs::open(home, flags, Mode::empty()) {
            Ok(fd) => fd,
            Err(rustix::io::Errno::NOENT) => match create {
                Create::Never => return Ok(None),
                Create::IfMissing => {
                    DirBuilder::new()
                        .mode(0o700)
                        .recursive(true)
                        .create(home)
                        .map_err(|error| io_error(home, error))?;
                    fs::open(home, flags, Mode::empty()).map_err(|error| io_error(home, error))?
                }
            },
            Err(error) => return Err(io_error(home, error)),
        };
        let fd = File::from(fd);
        if fd.metadata().map_err(|e| io_error(home, e))?.uid()
            != rustix::process::geteuid().as_raw()
        {
            return Err(io_error(home, "directory belongs to a different user"));
        }
        Ok(Some(Self { home, fd }))
    }

    fn open_file(&self, name: &str, flags: OFlags) -> io::Result<File> {
        let flags = flags | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let fd = File::from(fs::openat(&self.fd, name, flags, PRIVATE)?);
        let info = fd.metadata()?;
        if !info.is_file() || info.nlink() != 1 || info.uid() != rustix::process::geteuid().as_raw()
        {
            return Err(io::Error::other(
                "file is not a private regular file owned by this user",
            ));
        }
        Ok(fd)
    }

    pub(super) fn lock(&self) -> Result<File, SaveError> {
        let file = self.lock_file("auth.lock")?;
        file.lock()
            .map_err(|error| io_error(&self.home.join("auth.lock"), error))?;
        Ok(file)
    }

    pub(crate) fn lock_file(&self, name: &str) -> Result<File, SaveError> {
        let path = self.home.join(name);
        let file = self
            .open_file(name, OFlags::RDWR | OFlags::CREATE)
            .map_err(|error| io_error(&path, error))?;
        check_mode(&file, &path, 0o600)?;
        Ok(file)
    }

    pub(super) fn begin_update(
        &self,
        mode: ReadMode,
    ) -> Result<(Update<'_, 'home>, Document), SaveError> {
        let update = Update {
            directory: self,
            _lock: self.lock()?,
        };
        let doc = self.read(mode)?;
        Ok((update, doc))
    }

    pub(super) fn read(&self, mode: ReadMode) -> Result<Document, SaveError> {
        let strict = match mode {
            ReadMode::Provider => false,
            ReadMode::Mcp => true,
        };
        let path = auth_path(self.home);
        let doc: Document =
            self.read_json(FILE, strict, |doc| matches!(doc, Document::Versioned(_)))?;
        if let Some(version) = doc.unsupported_version() {
            return Err(SaveError::Malformed {
                path,
                reason: format!("unsupported credential document version {version}"),
            });
        }
        Ok(doc)
    }

    pub(crate) fn read_private_json<T>(&self, name: &str) -> Result<T, SaveError>
    where
        T: serde::de::DeserializeOwned + Default,
    {
        self.read_json(name, true, |_| false)
    }

    fn read_json<T>(
        &self,
        name: &str,
        strict: bool,
        require_private: impl FnOnce(&T) -> bool,
    ) -> Result<T, SaveError>
    where
        T: serde::de::DeserializeOwned + Default,
    {
        if strict {
            self.require_private_home()?;
        }
        let path = self.home.join(name);
        let fd = match self.open_file(name, OFlags::RDONLY) {
            Ok(fd) => fd,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(T::default()),
            Err(error) => return Err(io_error(&path, error)),
        };
        if strict {
            check_mode(&fd, &path, 0o600)?;
        }
        let mut bytes = Vec::new();
        (&fd)
            .take(LIMIT + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| io_error(&path, error))?;
        if bytes.len() as u64 > LIMIT {
            return Err(SaveError::Malformed {
                path,
                reason: "file is too large".to_owned(),
            });
        }
        let document = serde_json::from_slice(&bytes).map_err(|error| SaveError::Malformed {
            path: path.clone(),
            reason: format!(
                "invalid JSON at line {}, column {}",
                error.line(),
                error.column()
            ),
        })?;
        if !strict && require_private(&document) {
            self.require_private_home()?;
            check_mode(&fd, &path, 0o600)?;
        }
        Ok(document)
    }

    pub(crate) fn require_private_home(&self) -> Result<(), SaveError> {
        check_mode(&self.fd, self.home, 0o700)
    }

    pub(crate) fn replace_json(
        &self,
        dest: &str,
        document: &impl serde::Serialize,
    ) -> Result<(), SaveError> {
        self.replace_json_bytes(dest, serde_json::to_vec_pretty(document))
    }

    pub(crate) fn replace_compact_json(
        &self,
        dest: &str,
        document: &impl serde::Serialize,
    ) -> Result<(), SaveError> {
        self.replace_json_bytes(dest, serde_json::to_vec(document))
    }

    fn replace_json_bytes(
        &self,
        dest: &str,
        body: Result<Vec<u8>, serde_json::Error>,
    ) -> Result<(), SaveError> {
        let path = self.home.join(dest);
        let mut body = body.map_err(|_encode_error| io_error(&path, "cannot encode JSON"))?;
        body.push(b'\n');
        if body.len() as u64 > LIMIT {
            return Err(io_error(&path, "file is too large"));
        }
        let suffix = nonce().map_err(|error| io_error(&path, error))?;
        let name = format!(".{dest}-{suffix}.tmp");
        let mut fd = self
            .open_file(&name, OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL)
            .map_err(|error| io_error(&path, error))?;
        let stored = fd
            .write_all(&body)
            .and_then(|()| fd.sync_all())
            .and_then(|()| {
                fs::renameat(&self.fd, name.as_str(), &self.fd, dest).map_err(Into::into)
            });
        if let Err(error) = stored {
            let _ = fs::unlinkat(&self.fd, name.as_str(), AtFlags::empty());
            return Err(io_error(&path, error));
        }
        self.fd.sync_all().map_err(|error| io_error(&path, error))
    }
}

fn check_mode(file: &File, path: &Path, mode: u32) -> Result<(), SaveError> {
    let info = file.metadata().map_err(|e| io_error(path, e))?;
    if info.mode() & 0o777 != mode {
        return Err(io_error(
            path,
            format!("expected owner-only mode {mode:04o}"),
        ));
    }
    Ok(())
}

pub(crate) fn nonce() -> Result<String, getrandom::Error> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes)?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

fn io_error(path: &Path, error: impl std::fmt::Display) -> SaveError {
    SaveError::Io {
        path: path.to_path_buf(),
        reason: error.to_string(),
    }
}
