//! MAN-674: how `manta dataset export` touches the disk. Every file is
//! created once (`create_new`); `split.json` is replaced by a rename; a
//! failed run removes what it created, lock included; and nothing is
//! written inside a git work tree, so recording-derived clips stay out of
//! repositories.

use anyhow::{bail, Context, Result};
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};

/// The `.git` (file or folder) of the git work tree holding `out`, if any.
/// Resolves the nearest existing ancestor of `out` (symlinks and `..`
/// included), so a link into a repository is caught, then walks up from
/// there; folders still to be created cannot hold a `.git` of their own.
pub(super) fn git_work_tree(out: &Path) -> Result<Option<PathBuf>> {
    let abs = if out.is_absolute() {
        out.to_path_buf()
    } else {
        std::env::current_dir()
            .context("cannot read the current folder")?
            .join(out)
    };
    let Some(existing) = abs.ancestors().find(|a| a.exists()) else {
        return Ok(None);
    };
    let real = std::fs::canonicalize(existing)
        .with_context(|| format!("cannot resolve {}", existing.display()))?;
    Ok(real
        .ancestors()
        .map(|a| a.join(".git"))
        .find(|g| g.exists()))
}

/// The files and folders one export created, removed again unless the
/// export finishes.
#[derive(Default)]
pub(super) struct Written {
    files: Vec<PathBuf>,
    dirs: Vec<PathBuf>,
}

impl Written {
    /// Creates `path`, refusing an existing file.
    pub(super) fn create_new(&mut self, path: &Path) -> Result<File> {
        let f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .with_context(|| format!("cannot create {}", path.display()))?;
        self.files.push(path.to_path_buf());
        Ok(f)
    }

    /// Writes `bytes` to a new file at `path`.
    pub(super) fn write_new(&mut self, path: &Path, bytes: &[u8]) -> Result<()> {
        let mut f = self.create_new(path)?;
        f.write_all(bytes)
            .and_then(|()| f.sync_all())
            .with_context(|| format!("cannot write {}", path.display()))
    }

    /// Creates `dir` and any missing parents, remembering each one it made.
    pub(super) fn create_dir_all(&mut self, dir: &Path) -> Result<()> {
        let mut missing: Vec<PathBuf> = dir
            .ancestors()
            .take_while(|a| !a.as_os_str().is_empty() && !a.exists())
            .map(Path::to_path_buf)
            .collect();
        std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
        missing.reverse();
        self.dirs.extend(missing);
        Ok(())
    }

    /// Removes everything recorded, newest first; folders only when empty.
    pub(super) fn remove_all(&mut self) {
        for f in self.files.drain(..).rev() {
            let _ = std::fs::remove_file(f);
        }
        for d in self.dirs.drain(..).rev() {
            let _ = std::fs::remove_dir(d);
        }
    }

    /// Keeps everything recorded.
    pub(super) fn keep(&mut self) {
        self.files.clear();
        self.dirs.clear();
    }
}

/// The dataset's `export.lock`, taken before anything else is written.
pub(super) struct Lock {
    path: PathBuf,
}

impl Lock {
    pub(super) fn take(out: &Path) -> Result<Lock> {
        let path = out.join("export.lock");
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(_) => Ok(Lock { path }),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => bail!(
                "{} exists: another export is writing this dataset, or one was stopped; remove the file if none is running",
                path.display()
            ),
            Err(e) => Err(e).with_context(|| format!("cannot create {}", path.display())),
        }
    }

    pub(super) fn release(self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Replaces `path` with `bytes` through a temporary file and a rename, so a
/// reader never sees half a file.
pub(super) fn replace_atomically(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = path.with_extension("json.tmp");
    let mut f = File::create(&tmp).with_context(|| format!("cannot create {}", tmp.display()))?;
    f.write_all(bytes)
        .and_then(|()| f.sync_all())
        .with_context(|| format!("cannot write {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("cannot replace {}", path.display()))
}
