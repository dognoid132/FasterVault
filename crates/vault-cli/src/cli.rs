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
        // use current_dir as default if vault is not given
        let vault = match &self.vault {
            Some(path) => path.clone(),
            None => env::current_dir()?,
        };

        // change to absolute path and analyse symlink
        // canonicalize return err if the path doesnt exist, or the non-final component is not a dir
        let vault = fs::canonicalize(&vault).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("cant access Vault {}: {error}", vault.display()),
            )
        })?;

        if !vault.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("The input Vault:{}, is not a dir", vault.display()),
            ));
        }

        // analyse the files arg
        let mut files = Vec::new();

        for input in &self.files {
            // if not absolute, search from vault
            let path = if input.is_absolute() {
                input.clone()
            } else {
                vault.join(input)
            };

            let path = fs::canonicalize(&path).map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!("cant access the file {}: {error}", path.display()),
                )
            })?;

            if !path.starts_with(&vault) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("no file {} exists in Vault", path.display()),
                ));
            }

            if !path.is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("{} is not a file", path.display()),
                ));
            }

            if !files.contains(&path) {
                files.push(path);
            }
        }

        // Update the arguments only after all validation succeeds.
        self.vault = Some(vault);
        self.files = files;

        Ok(())
    }
}
