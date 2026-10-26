use std::{
    collections::BTreeSet,
    fs, io,
    path::{Component, Path, PathBuf},
};
use walkdir::WalkDir;

/// A note's unchanged UTF-8 source and canonical Vault-relative path.
#[derive(Debug)]
pub struct SourceDocument {
    pub file_path: PathBuf,
    pub text: String,
}

/// File discovery and reading for one canonical Vault root.
pub struct VaultFiles {
    root: PathBuf,
}

impl VaultFiles {
    pub fn new(root: &Path) -> io::Result<Self> {
        let root = fs::canonicalize(root)
            .map_err(|error| contextual_error("resolve Vault", root, error))?;
        if !root.is_dir() {
            return Err(invalid_input(format!(
                "Vault is not a directory: {}",
                root.display()
            )));
        }
        Ok(Self { root })
    }

    /// Returns the canonical Vault root used for all path checks.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Lists Markdown files in fixed order without following child symlinks.
    pub fn scan(&self) -> io::Result<Vec<PathBuf>> {
        let mut paths = BTreeSet::new();
        let entries = WalkDir::new(&self.root)
            .follow_links(false)
            .into_iter()
            .filter_entry(|entry| {
                entry.depth() == 0
                    || !entry.file_type().is_dir()
                    || !is_excluded_name(entry.file_name())
            });
        for entry in entries {
            let entry = entry.map_err(|error| {
                io::Error::other(format!(
                    "cannot scan Vault {}: {error}",
                    self.root.display()
                ))
            })?;
            if entry.file_type().is_file() && is_markdown(entry.path()) {
                paths.insert(self.resolve(entry.path())?);
            }
        }
        Ok(paths.into_iter().collect())
    }

    /// An empty selection means the whole Vault; invalid selections fail.
    pub fn select(&self, requested: &[PathBuf]) -> io::Result<Vec<PathBuf>> {
        if requested.is_empty() {
            return self.scan();
        }
        requested
            .iter()
            .map(|path| self.resolve(path))
            .collect::<io::Result<BTreeSet<_>>>()
            .map(|paths| paths.into_iter().collect())
    }

    pub fn read(&self, path: &Path) -> io::Result<SourceDocument> {
        let file_path = self.resolve(path)?;
        let absolute = self.root.join(&file_path);
        let text = fs::read_to_string(&absolute)
            .map_err(|error| contextual_error("read Markdown", &absolute, error))?;
        Ok(SourceDocument { file_path, text })
    }

    fn resolve(&self, path: &Path) -> io::Result<PathBuf> {
        let candidate = if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.root.join(path)
        };
        let absolute = fs::canonicalize(&candidate)
            .map_err(|error| contextual_error("resolve file", &candidate, error))?;
        let relative = absolute
            .strip_prefix(&self.root)
            .map_err(|_| invalid_input(format!("file is outside the Vault: {}", path.display())))?;
        if contains_excluded_directory(relative)
            || (!path.is_absolute() && contains_excluded_directory(path))
        {
            return Err(invalid_input(format!(
                "file is in an excluded directory: {}",
                path.display()
            )));
        }
        if !absolute.is_file() || !is_markdown(&absolute) {
            return Err(invalid_input(format!(
                "file is not a Markdown file: {}",
                path.display()
            )));
        }
        if relative.to_str().is_none() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "file path is not valid UTF-8",
            ));
        }
        Ok(relative.to_path_buf())
    }
}

fn is_markdown(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("md"))
}

fn is_excluded_name(name: &std::ffi::OsStr) -> bool {
    name == ".obsidian" || name == ".git"
}

fn contains_excluded_directory(path: &Path) -> bool {
    path.components()
        .any(|part| matches!(part, Component::Normal(name) if is_excluded_name(name)))
}

fn invalid_input(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

fn contextual_error(action: &str, path: &Path, error: io::Error) -> io::Error {
    io::Error::new(
        error.kind(),
        format!("cannot {action} '{}': {error}", path.display()),
    )
}

// Resolve symlink ancestors before appending missing components. No directory is created here.
pub(crate) fn resolve_path(path: &Path) -> io::Result<PathBuf> {
    let absolute = if path.is_absolute() {
        path.to_owned()
    } else {
        std::env::current_dir()?.join(path)
    };
    let mut resolved = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::ParentDir => {
                resolved.pop();
            }
            Component::CurDir => {}
            other => {
                resolved.push(other.as_os_str());
                match fs::symlink_metadata(&resolved) {
                    Ok(_) => resolved = fs::canonicalize(&resolved)?,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error),
                }
            }
        }
    }
    Ok(resolved)
}
