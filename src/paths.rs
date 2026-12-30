use std::env;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

use fs2::FileExt;

use crate::util::display_path;

#[derive(Debug, Clone)]
pub struct Paths {
    pub dsh_home: PathBuf,
    pub profile: PathBuf,
    pub versions: PathBuf,
    pub lock_file: PathBuf,
    pub sessions: PathBuf,
}

impl Paths {
    pub fn discover() -> io::Result<Self> {
        let home = env::var_os("DSH_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                #[cfg(windows)]
                let user_home = env::var_os("USERPROFILE").or_else(|| env::var_os("HOME"));
                #[cfg(not(windows))]
                let user_home = env::var_os("HOME");
                user_home
                    .filter(|v| !v.is_empty())
                    .map(|h| PathBuf::from(h).join(".dsh"))
            })
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    "cannot find the home directory; set DSH_HOME",
                )
            })?;
        let dsh_home = absolute(&home)?;
        let profile = dsh_home.join("profiles").join("desktop");
        let store = match env::var_os("DVM_HOME").filter(|v| !v.is_empty()) {
            Some(v) => absolute(&PathBuf::from(v))?,
            None => dsh_home.join("dvm"),
        };
        let versions = store.join("versions");
        let lock_file = store.join("lock");
        let sessions = dsh_home.join("sessions");
        Ok(Self {
            dsh_home,
            profile,
            versions,
            lock_file,
            sessions,
        })
    }

    pub fn version(&self, name: &str) -> PathBuf {
        self.versions.join(name)
    }

    pub fn profile_parent(&self) -> &Path {
        self.profile
            .parent()
            .expect("profile path always has a parent")
    }

    pub fn ensure_store(&self) -> io::Result<()> {
        // Check before create_dir_all: a bad override must not create a
        // missing profile or place the store inside the profile being moved.
        let store = self.lock_file.parent().expect("lock has a parent");
        if is_path_within(store, &self.profile) || is_path_within(&self.versions, &self.profile) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "版本库不能位于 desktop profile 内，请检查 DVM_HOME",
            ));
        }
        fs::create_dir_all(&self.versions)?;
        fs::create_dir_all(self.profile_parent())
    }
}

fn absolute(path: &Path) -> io::Result<PathBuf> {
    std::path::absolute(path)
}

pub fn canonical_or_absolute(path: &Path) -> PathBuf {
    // Resolve existing parent aliases even if the final name is not created yet.
    for prefix in path.ancestors() {
        match fs::canonicalize(prefix) {
            Ok(mut base) => {
                if let Ok(suffix) = path.strip_prefix(prefix)
                    && !suffix.as_os_str().is_empty()
                {
                    base.push(suffix);
                }
                return base;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => break,
        }
    }
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

pub fn is_path_within(path: &Path, ancestor: &Path) -> bool {
    let path = canonical_or_absolute(path);
    let ancestor = canonical_or_absolute(ancestor);
    #[cfg(not(windows))]
    return path.starts_with(ancestor);

    #[cfg(windows)]
    {
        let path = PathBuf::from(display_path(&path));
        let ancestor = PathBuf::from(display_path(&ancestor));
        let path_parts: Vec<_> = path.components().collect();
        let ancestor_parts: Vec<_> = ancestor.components().collect();
        path_parts.len() >= ancestor_parts.len()
            && path_parts.iter().zip(&ancestor_parts).all(|(p, a)| {
                p.as_os_str().to_string_lossy().to_lowercase()
                    == a.as_os_str().to_string_lossy().to_lowercase()
            })
    }
}

pub struct StoreLock {
    file: File,
    #[allow(dead_code)]
    path: PathBuf,
}

impl StoreLock {
    /// Serialize dvm mutations. The lock is advisory: DSH Desktop does not take it.
    pub fn acquire(paths: &Paths) -> io::Result<Self> {
        paths.ensure_store()?;
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&paths.lock_file)?;
        file.lock_exclusive()?;
        Ok(Self {
            file,
            path: paths.lock_file.clone(),
        })
    }
}

impl Drop for StoreLock {
    fn drop(&mut self) {
        let _ = FileExt::unlock(&self.file);
    }
}

pub fn print_paths(paths: &Paths) {
    println!("DSH home:       {}", display_path(&paths.dsh_home));
    println!("Desktop profile: {}", display_path(&paths.profile));
    println!("Versions:       {}", display_path(&paths.versions));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_joins_under_versions() {
        let p = Paths {
            dsh_home: PathBuf::from("/h"),
            profile: PathBuf::from("/h/profiles/desktop"),
            versions: PathBuf::from("/h/dvm/versions"),
            lock_file: PathBuf::from("/h/dvm/lock"),
            sessions: PathBuf::from("/h/sessions"),
        };
        assert_eq!(p.version("work"), PathBuf::from("/h/dvm/versions/work"));
    }
}
