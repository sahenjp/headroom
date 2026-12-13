//! An authenticated local owner can recover a tool string without sending
//! a digest, path, header or retrieval tool to the provider. New directories
//! and files only. No implicit home directory, eviction, replacement or
//! append. The files remain until their owner removes them.
use super::{io, PathBuf, Result};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs::{self, File, Metadata, OpenOptions},
    io::{Read, Seek, Write},
    os::{
        fd::AsRawFd,
        unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    },
    path::Path,
    time::{Duration, Instant},
};

const MAX_RECORDS: usize = 128;
const LIFETIME: Duration = Duration::from_secs(1800);

pub(super) struct Store {
    directory: File,
    location: PathBuf,
    created: Instant,
    // A held descriptor also lets us verify duplicate writes without ever
    // opening an existing path (which could have been replaced).
    records: HashMap<String, File>,
    failed: bool,
}

fn require(condition: bool) -> Result<()> {
    if condition {
        Ok(())
    } else {
        Err(io::Error::other("private archive unavailable"))
    }
}

// Resolve new children against the pinned descriptor. A rename of an
// ancestor must not redirect a sensitive write to another directory.
fn pinned(directory: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", directory.as_raw_fd()))
}

fn private(file: &File, path: &Path, directory: bool) -> Result<Metadata> {
    let fd = file.metadata()?;
    let entry = fs::symlink_metadata(path)?;
    require(fd.dev() == entry.dev() && fd.ino() == entry.ino())?;
    require(fd.uid() == fs::metadata("/proc/self")?.uid())?;
    if directory {
        require(fd.is_dir() && fd.mode() & 0o7777 == 0o700)?;
        require(fs::canonicalize(path)? == path)?;
    } else {
        require(fd.is_file() && fd.mode() & 0o7777 == 0o600 && fd.nlink() == 1)?;
    }
    Ok(fd)
}

// Restoration looks up the summary hash. Do not admit an ambiguous
// directory, even if another process added a second name under that key.
fn check_key(directory: &File, key: &str, expected: usize) -> Result<()> {
    let prefix = format!("{key}.");
    let mut matching = 0;
    for (index, entry) in fs::read_dir(pinned(directory))?.enumerate() {
        require(index < MAX_RECORDS)?;
        if entry?
            .file_name()
            .as_encoded_bytes()
            .starts_with(prefix.as_bytes())
        {
            matching += 1;
        }
    }
    require(matching == expected)
}

fn verify(file: &mut File, path: &Path, expected: &[u8]) -> Result<()> {
    require(private(file, path, false)?.len() == expected.len() as u64)?;
    file.rewind()?;
    let mut check = vec![0; expected.len()];
    file.read_exact(&mut check)?;
    require(check == expected)?;
    require(private(file, path, false)?.len() == expected.len() as u64)
}

impl Store {
    pub(super) fn create(location: PathBuf) -> Result<Self> {
        require(location.is_absolute())?;
        let parent = location
            .parent()
            .ok_or_else(|| io::Error::other("missing parent"))?;
        let name = location
            .file_name()
            .ok_or_else(|| io::Error::other("missing directory name"))?;
        require(fs::symlink_metadata(parent)?.is_dir())?;
        let root = File::open(parent)?;
        private(&root, parent, true)?;
        let path = pinned(&root).join(name);
        fs::DirBuilder::new().mode(0o700).create(&path)?;
        let directory = File::open(path)?;
        private(&directory, &location, true)?;
        root.sync_all()?;
        Ok(Self {
            directory,
            location,
            created: Instant::now(),
            records: HashMap::new(),
            failed: false,
        })
    }

    pub(super) fn save(&mut self, original: &str, preview: &str) -> Result<()> {
        require(!self.failed && self.created.elapsed() < LIFETIME)?;
        // 128 distinct source strings of at most 128 KiB: 16 MiB total.
        require(!original.is_empty() && original.len() <= super::rules::MAX_TEXT)?;
        let key = format!("{:x}", Sha256::digest(preview.as_bytes()));
        let hash = format!("{:x}", Sha256::digest(original.as_bytes()));
        let path = pinned(&self.directory).join(format!("{key}.{hash}.txt"));
        private(&self.directory, &self.location, true)?;
        if let Some(existing) = self.records.get_mut(&key) {
            // Same summary, different original? Neither reuse nor overwrite
            // the existing mapping. Only re-admit a byte-exact repeat.
            check_key(&self.directory, &key, 1)?;
            return verify(existing, &path, original.as_bytes());
        }
        require(self.records.len() < MAX_RECORDS)?;
        check_key(&self.directory, &key, 0)?;
        // Any error after this point latches writes off, even if a partial
        // file remains. A failed write must not let us exceed the quota.
        self.failed = true;
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        private(&file, &path, false)?;
        file.write_all(original.as_bytes())?;
        file.sync_all()?;
        self.directory.sync_all()?;
        verify(&mut file, &path, original.as_bytes())?;
        private(&self.directory, &self.location, true)?;
        check_key(&self.directory, &key, 1)?;
        self.records.insert(key, file);
        self.failed = false;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    struct Temp(PathBuf);
    impl Temp {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "headroom-tools-{}-{}-{label}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn archive_refuses_unsafe_parents_and_never_reuses_a_target() {
        let root = Temp::new("root");
        assert!(Store::create(PathBuf::from("relative")).is_err());
        let path = root.0.join("data");
        let _store = Store::create(path.clone()).unwrap();
        assert!(Store::create(path.clone()).is_err());
        let redirect = root.0.join("elsewhere");
        symlink(&path, &redirect).unwrap();
        assert!(Store::create(redirect.join("other")).is_err());
        assert!(!path.join("other").exists());
        fs::set_permissions(&root.0, fs::Permissions::from_mode(0o750)).unwrap();
        assert!(Store::create(root.0.join("new")).is_err());
    }

    #[test]
    fn same_preview_is_not_authority_to_overwrite_or_reuse_a_different_source() {
        let root = Temp::new("verify");
        let mut store = Store::create(root.0.join("data")).unwrap();
        store.save("first", "summary").unwrap();
        store.save("first", "summary").unwrap();
        assert!(store.save("second", "summary").is_err());
        let entry = fs::read_dir(&store.location)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        assert_eq!(fs::read(&entry).unwrap(), b"first");
        let prefix = entry
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .split('.')
            .next()
            .unwrap();
        let alias = store.location.join(format!("{prefix}.different.txt"));
        symlink(&entry, &alias).unwrap();
        assert!(store.save("first", "summary").is_err());
        fs::remove_file(alias).unwrap();
        fs::write(&entry, b"other").unwrap();
        assert!(store.save("first", "summary").is_err());
        assert_eq!(fs::read(&entry).unwrap(), b"other");
        assert_eq!(fs::read_dir(&store.location).unwrap().count(), 1);
    }

    #[test]
    fn limited_age_capacity_and_hard_link_preserve_existing_records() {
        let root = Temp::new("capacity");
        let mut store = Store::create(root.0.join("data")).unwrap();
        for n in 0..MAX_RECORDS {
            store.save("source", &n.to_string()).unwrap();
        }
        assert!(store.save("source", "overflow").is_err());
        assert_eq!(fs::read_dir(&store.location).unwrap().count(), MAX_RECORDS);
        store.save("source", "0").unwrap();
        store.created -= LIFETIME;
        assert!(store.save("source", "0").is_err());

        let mut store = Store::create(root.0.join("links")).unwrap();
        store.save("source", "summary").unwrap();
        let entry = fs::read_dir(&store.location)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        fs::hard_link(&entry, root.0.join("duplicate")).unwrap();
        assert!(store.save("source", "summary").is_err());
    }
}
