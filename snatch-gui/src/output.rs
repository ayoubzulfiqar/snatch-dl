//! Publish completed files without replacing another job's output.

use std::ffi::CString;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

pub fn stage(directory: &Path) -> Result<tempfile::TempDir> {
    tempfile::Builder::new()
        .prefix(".snatch-work-")
        .tempdir_in(directory)
        .with_context(|| format!("could not stage output in {}", directory.display()))
}

pub fn publish(staged: &Path, preferred: &Path) -> Result<PathBuf> {
    let stem = preferred.file_stem().context("output has no filename")?;
    for index in 1..=10_000 {
        let candidate = if index == 1 {
            preferred.to_path_buf()
        } else {
            let mut name = stem.to_os_string();
            name.push(format!(" ({index})"));
            if let Some(extension) = preferred.extension() {
                name.push(".");
                name.push(extension);
            }
            preferred.with_file_name(name)
        };

        match rename_noreplace(staged, &candidate) {
            Ok(()) => return Ok(candidate),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("could not publish {}", candidate.display()));
            }
        }
    }
    bail!(
        "could not find an unused filename for {}",
        preferred.display()
    );
}

pub fn rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
    let from = CString::new(from.as_os_str().as_bytes())?;
    let to = CString::new(to.as_os_str().as_bytes())?;
    // SAFETY: both paths are valid C strings and remain alive for the call.
    let result = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publishing_keeps_an_existing_file_and_uses_the_next_name() {
        let dir = tempfile::tempdir().unwrap();
        let staging = stage(dir.path()).unwrap();
        let staged = staging.path().join("file");
        let existing = dir.path().join("file.mp4");
        std::fs::write(&existing, b"previous").unwrap();
        std::fs::write(&staged, b"completed").unwrap();
        let result = publish(&staged, &existing).unwrap();
        assert_eq!(result, dir.path().join("file (2).mp4"));
        assert_eq!(std::fs::read(existing).unwrap(), b"previous");
        assert_eq!(std::fs::read(result).unwrap(), b"completed");
    }
}
