//! File changes that can be taken back: `scpm init` and `scpm convert` record everything they
//! do, and undo it (newest first) when the result doesn't load.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// A file operation that failed, as a message naming the path.
#[derive(Debug)]
pub struct WriteError(pub String);

fn io_error(what: &str, path: &Path, e: io::Error) -> WriteError {
    WriteError(format!("cannot {what} {}: {e}", path.display()))
}

enum Op {
    /// A directory or file this writer created.
    Created(PathBuf),
    /// A file appended to, with its previous content.
    Appended(PathBuf, Vec<u8>),
    Renamed {
        from: PathBuf,
        to: PathBuf,
    },
    /// A file removed, with its content.
    Removed(PathBuf, Vec<u8>),
    /// An existing file overwritten, with its previous content.
    Replaced(PathBuf, Vec<u8>),
}

#[derive(Default)]
pub struct Writer {
    ops: Vec<Op>,
}

impl Writer {
    pub fn create_dir_all(&mut self, dir: &Path) -> Result<(), WriteError> {
        let missing: Vec<PathBuf> = dir.ancestors().take_while(|a| !a.exists()).map(Path::to_path_buf).collect();
        // One at a time, each recorded once made: a failure part way still undoes the others.
        for d in missing.into_iter().rev() {
            match fs::create_dir(&d) {
                Ok(()) => self.ops.push(Op::Created(d)),
                // `a/b/..` once `a/b` exists: it was never missing, so nothing to record.
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists && d.is_dir() => {}
                Err(e) => return Err(io_error("create", &d, e)),
            }
        }
        Ok(())
    }

    /// Writes a new file (and its missing parent directories); never overwrites one.
    pub fn write(&mut self, path: &Path, content: &str) -> Result<(), WriteError> {
        if let Some(parent) = path.parent() {
            self.create_dir_all(parent)?;
        }
        // `create_new`: a file that appeared since the caller's check is not overwritten either.
        let mut f =
            fs::OpenOptions::new().write(true).create_new(true).open(path).map_err(|e| io_error("write", path, e))?;
        self.ops.push(Op::Created(path.to_path_buf()));
        io::Write::write_all(&mut f, content.as_bytes()).map_err(|e| io_error("write", path, e))
    }

    /// Writes a new file, or replaces an existing regular file while recording its previous
    /// content for [`Self::undo`]. Returns `true` when an existing file was replaced. Symlinks
    /// are rejected so replacing a workspace path never follows a link outside the workspace.
    pub fn write_or_replace(&mut self, path: &Path, content: &str) -> Result<bool, WriteError> {
        match fs::symlink_metadata(path) {
            Ok(meta) if meta.file_type().is_symlink() => {
                Err(WriteError(format!("{} is a symbolic link; refusing to overwrite", path.display())))
            }
            Ok(_) => {
                let original = fs::read(path).map_err(|e| io_error("read", path, e))?;
                self.ops.push(Op::Replaced(path.to_path_buf(), original));
                fs::write(path, content.as_bytes()).map_err(|e| io_error("write", path, e))?;
                Ok(true)
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                self.write(path, content)?;
                Ok(false)
            }
            Err(e) => Err(io_error("stat", path, e)),
        }
    }

    pub fn append(&mut self, path: &Path, original: &[u8], extra: &[u8]) -> Result<(), WriteError> {
        // Recorded first: a write that fails part way still gets the original back on undo.
        self.ops.push(Op::Appended(path.to_path_buf(), original.to_vec()));
        fs::write(path, [original, extra].concat()).map_err(|e| io_error("write", path, e))
    }

    /// Moves a file or directory to a path that doesn't exist yet.
    pub fn rename(&mut self, from: &Path, to: &Path) -> Result<(), WriteError> {
        if to.exists() {
            return Err(WriteError(format!("{} already exists", to.display())));
        }
        fs::rename(from, to).map_err(|e| io_error("move", from, e))?;
        self.ops.push(Op::Renamed { from: from.to_path_buf(), to: to.to_path_buf() });
        Ok(())
    }

    pub fn remove_file(&mut self, path: &Path) -> Result<(), WriteError> {
        let content = fs::read(path).map_err(|e| io_error("read", path, e))?;
        fs::remove_file(path).map_err(|e| io_error("remove", path, e))?;
        self.ops.push(Op::Removed(path.to_path_buf(), content));
        Ok(())
    }

    /// The files created, in the order written.
    pub fn created_files(&self) -> Vec<PathBuf> {
        self.ops
            .iter()
            .filter_map(|op| match op {
                Op::Created(p) if p.is_file() => Some(p.clone()),
                _ => None,
            })
            .collect()
    }

    /// The files appended to.
    pub fn appended(&self) -> Vec<PathBuf> {
        self.ops
            .iter()
            .filter_map(|op| match op {
                Op::Appended(p, _) => Some(p.clone()),
                _ => None,
            })
            .collect()
    }

    /// The files appended to or replaced.
    pub fn updated_files(&self) -> Vec<PathBuf> {
        self.ops
            .iter()
            .filter_map(|op| match op {
                Op::Appended(p, _) | Op::Replaced(p, _) => Some(p.clone()),
                _ => None,
            })
            .collect()
    }

    /// Takes back everything, newest first. Best effort: a directory that is no longer empty
    /// stays.
    pub fn undo(&mut self) {
        for op in self.ops.drain(..).rev() {
            match op {
                Op::Created(path) if path.is_dir() => {
                    let _ = fs::remove_dir(&path);
                }
                Op::Created(path) => {
                    let _ = fs::remove_file(&path);
                }
                Op::Appended(path, original) | Op::Removed(path, original) | Op::Replaced(path, original) => {
                    let _ = fs::write(path, original);
                }
                Op::Renamed { from, to } => {
                    let _ = fs::rename(to, from);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn undo_takes_back_every_kind_of_change_newest_first() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir(root.join("src")).unwrap();
        fs::write(root.join("src/a.scala"), "a").unwrap();
        fs::write(root.join("scpm.yaml"), "scala: 3.9.0\n").unwrap();
        fs::write(root.join(".gitignore"), "x\n").unwrap();

        let mut w = Writer::default();
        w.create_dir_all(&root.join("modules/app")).unwrap();
        w.rename(&root.join("src"), &root.join("modules/app/src")).unwrap();
        w.write(&root.join("modules/app/scpm.yaml"), "new").unwrap();
        w.remove_file(&root.join("scpm.yaml")).unwrap();
        w.append(&root.join(".gitignore"), b"x\n", b"y\n").unwrap();
        assert!(w.rename(&root.join("nope"), &root.join(".gitignore")).is_err(), "never replaces a path");
        assert_eq!(w.created_files(), [root.join("modules/app/scpm.yaml")]);
        w.undo();

        assert_eq!(fs::read_to_string(root.join("src/a.scala")).unwrap(), "a");
        assert_eq!(fs::read_to_string(root.join("scpm.yaml")).unwrap(), "scala: 3.9.0\n");
        assert_eq!(fs::read_to_string(root.join(".gitignore")).unwrap(), "x\n");
        assert!(!root.join("modules").exists());
    }

    #[test]
    fn a_path_through_a_new_directory_and_back_is_created() {
        let tmp = tempfile::tempdir().unwrap();
        let mut w = Writer::default();
        w.create_dir_all(&tmp.path().join("foo/../bar")).unwrap();
        assert!(tmp.path().join("bar").is_dir() && tmp.path().join("foo").is_dir());
        w.undo();
        assert!(!tmp.path().join("bar").exists() && !tmp.path().join("foo").exists());
    }

    #[test]
    fn write_or_replace_restores_overwritten_file_on_undo() {
        let tmp = tempfile::tempdir().unwrap();
        let existing = tmp.path().join("scpm.yaml");
        let fresh = tmp.path().join("nested/scpm.yaml");
        fs::write(&existing, "original\n").unwrap();

        let mut w = Writer::default();
        assert!(w.write_or_replace(&existing, "replaced\n").unwrap());
        assert!(!w.write_or_replace(&fresh, "created\n").unwrap());
        assert_eq!(fs::read_to_string(&existing).unwrap(), "replaced\n");
        assert_eq!(fs::read_to_string(&fresh).unwrap(), "created\n");
        assert_eq!(w.created_files(), std::slice::from_ref(&fresh));
        assert_eq!(w.updated_files(), std::slice::from_ref(&existing));

        w.undo();
        assert_eq!(fs::read_to_string(&existing).unwrap(), "original\n");
        assert!(!fresh.exists());
    }

    #[cfg(unix)]
    #[test]
    fn write_or_replace_refuses_symlinks() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tmp.path().join("outside.txt");
        let link = tmp.path().join("link.txt");
        fs::write(&outside, "secret\n").unwrap();
        std::os::unix::fs::symlink(&outside, &link).unwrap();

        let mut w = Writer::default();
        assert!(w.write_or_replace(&link, "clobbered\n").is_err());
        assert_eq!(fs::read_to_string(&outside).unwrap(), "secret\n");
    }
}
