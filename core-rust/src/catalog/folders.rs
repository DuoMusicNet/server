//! The browser can select an immediate child of one operator-approved
//! directory. It never supplies a filesystem path or walks the host.
use super::Failure;
use crate::{
    auth::digest,
    error::{ApiError, Result},
};
use rustix::{
    fd::OwnedFd,
    fs::{self as at, Mode, OFlags},
    io::Errno,
};
use std::{
    env, fs,
    path::{Path, PathBuf},
};

pub struct Folders {
    base: Option<PathBuf>,
    // Explicit, separate opt-in for creating new directories and importing
    // files. An existing read-only LIBRARY_BASE_DIR keeps that contract.
    home: Option<PathBuf>,
}

fn configured(key: &str, data: &Path) -> std::result::Result<Option<PathBuf>, Failure> {
    let Some(value) = env::var_os(key).filter(|p| !p.is_empty()) else {
        return Ok(None);
    };
    let raw = PathBuf::from(value);
    let path = raw.canonicalize().or_else(|_| std::path::absolute(raw))?;
    if path.parent().is_none() || data.starts_with(&path) || path.starts_with(data) {
        return Err(format!(
            "{key} must be separate from the server data and cannot be the filesystem root."
        )
        .into());
    }
    Ok(Some(path))
}

fn directory_at(parent: impl std::os::fd::AsFd, name: &str) -> Result<OwnedFd> {
    at::openat(
        parent,
        name,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::DIRECTORY | OFlags::NOFOLLOW,
        Mode::empty(),
    )
    .map_err(|_| ApiError::new(409, "FOLDER_UNAVAILABLE"))
}

pub fn valid_leaf(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 240
        && name.trim() == name
        && !name.starts_with('.')
        && !name.contains(['/', '\\', '\0'])
        && !name.chars().any(|c| c.is_control())
}

pub fn storage_error(e: Errno) -> ApiError {
    match e {
        Errno::NOSPC | Errno::DQUOT => ApiError::new(507, "LIBRARY_SPACE_LOW"),
        _ => ApiError::new(409, "LIBRARY_NOT_WRITABLE"),
    }
}

impl Folders {
    pub fn from_env(data: &Path) -> std::result::Result<Self, Failure> {
        Ok(Self {
            base: configured("LIBRARY_BASE_DIR", data)?,
            home: configured("DUOMUSIC_LIBRARY_HOME", data)?,
        })
    }
    pub fn configured(&self) -> bool {
        self.base.is_some()
    }
    pub fn base(&self) -> Option<&Path> {
        self.base.as_deref()
    }
    pub fn can_create(&self) -> bool {
        self.home
            .as_ref()
            .is_some_and(|p| self.base.as_ref() == Some(&p.join("libraries")))
    }
    fn home_fd(&self) -> Result<OwnedFd> {
        let home = self
            .home
            .as_deref()
            .ok_or_else(|| ApiError::new(403, "SOURCE_POLICY"))?;
        let mut dir = at::open(
            "/",
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::DIRECTORY,
            Mode::empty(),
        )
        .map_err(storage_error)?;
        for component in home.components() {
            if let std::path::Component::Normal(s) = component {
                dir = directory_at(
                    dir,
                    s.to_str()
                        .ok_or_else(|| ApiError::new(409, "FOLDER_UNAVAILABLE"))?,
                )?;
            }
        }
        Ok(dir)
    }
    pub fn planned(&self, name: &str) -> Result<PathBuf> {
        if !self.can_create() {
            return Err(ApiError::new(403, "SOURCE_POLICY"));
        }
        if !valid_leaf(name) || name.chars().count() > 80 {
            return Err(ApiError::new(400, "INVALID_FOLDER_NAME"));
        }
        Ok(self.base.as_ref().unwrap().join(name))
    }
    pub fn create(&self, name: &str) -> Result<()> {
        let path = self.planned(name)?;
        let parent = directory_at(self.home_fd()?, "libraries")?;
        at::mkdirat(&parent, name, Mode::from_raw_mode(0o750)).map_err(|e| {
            if e == Errno::EXIST {
                ApiError::new(409, "FOLDER_EXISTS")
            } else {
                storage_error(e)
            }
        })?;
        if !self.allowed(&path) {
            return Err(ApiError::new(409, "FOLDER_UNAVAILABLE"));
        }
        Ok(())
    }
    pub fn upload_path(&self, root: &Path) -> Option<PathBuf> {
        let home = self.home.as_ref()?;
        if root == home.join("music")
            || self.can_create()
                && root.parent() == self.base.as_deref()
                && root.file_name()?.to_str().is_some_and(valid_leaf)
        {
            Some(root.join("Subidas"))
        } else {
            None
        }
    }
    pub fn uploads(&self, root: &Path, create: bool) -> Result<OwnedFd> {
        if self.upload_path(root).is_none() {
            return Err(ApiError::new(403, "UPLOAD_DISABLED"));
        }
        let home = self.home_fd()?;
        let dir = if root == self.home.as_ref().unwrap().join("music") {
            directory_at(home, "music")?
        } else {
            let name = root
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or_else(|| ApiError::new(409, "FOLDER_UNAVAILABLE"))?;
            directory_at(directory_at(home, "libraries")?, name)?
        };
        if create {
            // The main music root is mounted read-only by systemd. Its
            // pre-created Subidas directory has a separate writable mount.
            if let Ok(existing) = directory_at(&dir, "Subidas") {
                return Ok(existing);
            }
            match at::mkdirat(&dir, "Subidas", Mode::from_raw_mode(0o750)) {
                Ok(()) | Err(Errno::EXIST) => {}
                Err(e) => return Err(storage_error(e)),
            }
        }
        directory_at(dir, "Subidas")
    }
    pub fn in_scope(&self, path: &Path) -> bool {
        let Some(base) = &self.base else { return false };
        path.parent() == Some(base)
            && path
                .file_name()
                .and_then(|v| v.to_str())
                .is_some_and(|s| !s.starts_with('.') && !s.chars().any(char::is_control))
    }
    pub fn allowed(&self, path: &Path) -> bool {
        self.in_scope(path)
            && fs::symlink_metadata(path).is_ok_and(|s| s.is_dir())
            && path.canonicalize().is_ok_and(|real| real == path)
    }

    pub fn choices(&self, roots: &[PathBuf]) -> Result<Vec<(String, PathBuf)>> {
        let base = self
            .base
            .as_ref()
            .ok_or_else(|| ApiError::new(403, "SOURCE_POLICY"))?;
        let missing = || ApiError::new(409, "LIBRARY_NOT_MOUNTED");
        if !base.canonicalize().is_ok_and(|path| &path == base) {
            return Err(missing());
        }
        let mut choices = Vec::new();
        for entry in fs::read_dir(base).map_err(|_| missing())? {
            let path = entry.map_err(|_| missing())?.path();
            if !self.allowed(&path)
                || roots
                    .iter()
                    .any(|r| r.starts_with(&path) || path.starts_with(r))
            {
                continue;
            }
            if choices.len() >= 256 {
                return Err(ApiError::new(409, "TOO_MANY_FOLDERS"));
            }
            let key = digest(&format!("local\0{}", path.display()));
            choices.push((key, path));
        }
        choices.sort_by(|a, b| a.1.cmp(&b.1));
        Ok(choices)
    }
}
