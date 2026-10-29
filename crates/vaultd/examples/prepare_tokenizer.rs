//! Download once during development; the daemon never downloads model assets.
use sha2::{Digest, Sha256};
use std::{error::Error, fs, process::Command};
use vaultd::{TOKENIZER_REVISION, TOKENIZER_SHA256, tokenizer_path};

fn main() -> Result<(), Box<dyn Error>> {
    let path = tokenizer_path();
    if fs::read(&path).is_ok_and(|bytes| format!("{:x}", Sha256::digest(bytes)) == TOKENIZER_SHA256)
    {
        println!("Pinned tokenizer is already initialized.");
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let temporary = path.with_extension(format!("download-{}", std::process::id()));
    let result = (|| -> Result<(), Box<dyn Error>> {
        let url = format!(
            "https://huggingface.co/intfloat/multilingual-e5-small/resolve/{TOKENIZER_REVISION}/tokenizer.json"
        );
        let status = Command::new("curl")
            .args([
                "--fail",
                "--location",
                "--silent",
                "--show-error",
                "--max-time",
                "180",
                "--output",
            ])
            .arg(&temporary)
            .arg(url)
            .status()?;
        if !status.success() {
            return Err("tokenizer download failed".into());
        }
        let bytes = fs::read(&temporary)?;
        if format!("{:x}", Sha256::digest(&bytes)) != TOKENIZER_SHA256 {
            return Err("tokenizer checksum mismatch".into());
        }
        // Validate the file before publishing it to the cache.
        tokenizers::Tokenizer::from_bytes(bytes).map_err(|e| e.to_string())?;
        fs::rename(&temporary, &path)?;
        println!("Pinned tokenizer initialized: {}", path.display());
        Ok(())
    })();
    let _ = fs::remove_file(temporary);
    result
}
