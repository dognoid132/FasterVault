use crate::commands::Commands;
use std::{env, fs, io, path::PathBuf};

use clap::{Args, Parser};

#[derive(Parser)]
#[command(
    name = "vault",
    version,
    about = "Fast search and RAG access for an Obsidian vault",
    arg_required_else_help = true
)]
pub struct Cli {
    #[command(flatten)]
    pub commons: CommonArgs,

    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Args, Debug)]
pub struct CommonArgs {
    #[arg(long, global = true)]
    pub vault: Option<PathBuf>,

    #[arg(short, long, global = true)]
    pub files: Vec<PathBuf>,
}

impl CommonArgs {
    pub fn resolve_paths(&mut self) -> io::Result<()> {
        self.resolve_scope(true)
    }

    /// Search selects saved paths, including notes that no longer exist on disk.
    pub fn resolve_search_paths(&mut self) -> io::Result<()> {
        self.resolve_scope(false)
    }

    fn resolve_scope(&mut self, require_files: bool) -> io::Result<()> {
        let root = match &self.vault {
            Some(root) => root.clone(),
            None => env::current_dir()?,
        };
        let vault = fs::canonicalize(&root).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("cannot access Vault {}: {error}", root.display()),
            )
        })?;
        if !vault.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Vault must be a directory",
            ));
        }
        let mut files = Vec::new();
        for input in &self.files {
            // Index resolves disk files; search keeps names from the saved snapshot.
            let absolute = if input.is_absolute() {
                input.clone()
            } else {
                vault.join(input)
            };
            let path = if require_files {
                fs::canonicalize(&absolute)?
            } else {
                // Keep snapshot lookup independent from the current filesystem, even if a symlink changed.
                absolute
            };
            // Resolve equivalent root prefixes (/var -> /private/var on macOS),
            // without requiring the saved note or its deleted parent to exist.
            let relative = match path.strip_prefix(&vault) {
                Ok(relative) => relative.to_owned(),
                Err(_) if !require_files => path
                    .ancestors()
                    .skip(1)
                    .find_map(|prefix| {
                        (fs::canonicalize(prefix).ok().as_deref() == Some(vault.as_path()))
                            .then(|| path.strip_prefix(prefix).unwrap().to_owned())
                    })
                    .ok_or_else(|| {
                        io::Error::new(io::ErrorKind::InvalidInput, "file is outside the Vault")
                    })?,
                Err(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "file is outside the Vault",
                    ));
                }
            };
            let mut normalized = PathBuf::new();
            for part in relative.components() {
                match part {
                    std::path::Component::Normal(name) => normalized.push(name),
                    std::path::Component::CurDir => {}
                    _ => {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "file scope must not contain '..'",
                        ));
                    }
                }
            }
            if normalized.as_os_str().is_empty() || (require_files && !path.is_file()) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "file scope must name a file",
                ));
            }
            if !files.contains(&normalized) {
                files.push(normalized);
            }
        }
        self.vault = Some(vault);
        self.files = files;
        Ok(())
    }
}
