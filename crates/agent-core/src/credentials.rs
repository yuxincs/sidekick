//! Secret storage is separate from portable agent state and transport.
use anyhow::{Context, Result, ensure};
use std::{fs, io::Write, path::PathBuf};
use uuid::Uuid;

pub trait CredentialStore: Send + Sync {
    /// Check whether this session can save a new pairing before claiming a code.
    fn prepare(&self) -> Result<()> {
        Ok(())
    }

    fn get(&self, id: &str) -> Result<String>;
    fn set(&self, id: &str, secret: &str) -> Result<()>;
    fn delete(&self, id: &str) -> Result<()>;
}

/// Private files for Linux and explicitly configured headless profiles.
pub struct FileCredentials(pub PathBuf);

const UNAVAILABLE: &str = "The credential is unavailable. Pair again.";

fn validate_file_id(id: &str) -> Result<()> {
    ensure!(
        Uuid::parse_str(id).is_ok() && id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-'),
        "Invalid credential identifier"
    );
    Ok(())
}

#[cfg(unix)]
mod private_files {
    use super::*;
    use rustix::{
        fd::OwnedFd,
        fs::{
            Access, AtFlags, FileType, Mode, OFlags, Stat, accessat, fstat, mkdirat, open, openat,
            renameat, statat, unlinkat,
        },
        io::Errno,
        process::geteuid,
    };
    use std::{io::Read, path::Path};

    impl FileCredentials {
        // Resolve the selected profile once. All credential operations are relative
        // to an open directory so replacing its pathname cannot redirect them.
        fn directory(&self, create: bool) -> Result<Option<OwnedFd>> {
            let name = self.0.file_name().context("Invalid credential directory")?;
            let parent = self
                .0
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            if create {
                fs::create_dir_all(parent)?;
            }
            let flags = OFlags::DIRECTORY | OFlags::RDONLY | OFlags::CLOEXEC;
            let profile = match open(parent, flags, Mode::empty()) {
                Err(Errno::NOENT) if !create => return Ok(None),
                result => result?,
            };
            let open_directory = || openat(&profile, name, flags | OFlags::NOFOLLOW, Mode::empty());
            let dir = match open_directory() {
                Err(Errno::NOENT) if create => {
                    match mkdirat(&profile, name, Mode::RWXU) {
                        Ok(()) | Err(Errno::EXIST) => {}
                        Err(error) => return Err(error.into()),
                    }
                    open_directory()?
                }
                Err(Errno::NOENT) => return Ok(None),
                result => result?,
            };
            let stat = fstat(&dir)?;
            ensure!(
                stat.st_uid == geteuid().as_raw() && stat.st_mode & 0o777 == 0o700,
                "The credentials directory must belong to this user and have permissions 0700"
            );
            Ok(Some(dir))
        }

        fn writable_directory(&self) -> Result<OwnedFd> {
            self.directory(true)?
                .context("Could not create the credentials directory")
        }
    }

    fn validate_token(stat: &Stat) -> Result<()> {
        ensure!(
            FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile
                && stat.st_nlink == 1
                && stat.st_uid == geteuid().as_raw()
                && stat.st_mode & 0o777 == 0o600,
            "The credential must be a private file owned by this user with permissions 0600"
        );
        Ok(())
    }

    fn existing_token(dir: &OwnedFd, id: &str) -> Result<bool> {
        match statat(dir, id, AtFlags::SYMLINK_NOFOLLOW) {
            Err(Errno::NOENT) => Ok(false),
            result => {
                validate_token(&result?)?;
                Ok(true)
            }
        }
    }

    impl CredentialStore for FileCredentials {
        fn prepare(&self) -> Result<()> {
            let dir = self.writable_directory()?;
            accessat(
                &dir,
                ".",
                Access::WRITE_OK | Access::EXEC_OK,
                AtFlags::EACCESS,
            )
            .context("This user cannot save credentials in the selected profile")?;
            Ok(())
        }

        fn get(&self, id: &str) -> Result<String> {
            validate_file_id(id)?;
            let dir = self.directory(false)?.context(UNAVAILABLE)?;
            ensure!(existing_token(&dir, id)?, UNAVAILABLE);
            let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
            let fd = openat(&dir, id, flags, Mode::empty())?;
            // Recheck the actual descriptor before reading in case the entry changed.
            validate_token(&fstat(&fd)?)?;
            let mut secret = String::new();
            fs::File::from(fd).read_to_string(&mut secret)?;
            Ok(secret)
        }

        fn set(&self, id: &str, secret: &str) -> Result<()> {
            validate_file_id(id)?;
            let dir = self.writable_directory()?;
            existing_token(&dir, id)?;
            let temp = format!(".{}.tmp", Uuid::new_v4());
            let flags =
                OFlags::WRONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::CREATE | OFlags::EXCL;
            let fd = openat(&dir, &temp, flags, Mode::RUSR | Mode::WUSR)?;
            let result = (|| -> Result<()> {
                validate_token(&fstat(&fd)?)?;
                let mut file = fs::File::from(fd);
                file.write_all(secret.as_bytes())?;
                file.sync_all()?;
                renameat(&dir, &temp, &dir, id)?;
                Ok(())
            })();
            if result.is_err() {
                let _ = unlinkat(&dir, &temp, AtFlags::empty());
            }
            result
        }

        fn delete(&self, id: &str) -> Result<()> {
            validate_file_id(id)?;
            let Some(dir) = self.directory(false)? else {
                return Ok(());
            };
            if existing_token(&dir, id)? {
                match unlinkat(&dir, id, AtFlags::empty()) {
                    Ok(()) | Err(Errno::NOENT) => {}
                    Err(error) => return Err(error.into()),
                }
            }
            Ok(())
        }
    }
}

#[cfg(not(unix))]
impl FileCredentials {
    fn path(&self, id: &str) -> Result<PathBuf> {
        validate_file_id(id)?;
        Ok(self.0.join(id))
    }
}
#[cfg(not(unix))]
impl CredentialStore for FileCredentials {
    fn get(&self, id: &str) -> Result<String> {
        fs::read_to_string(self.path(id)?).context(UNAVAILABLE)
    }
    fn set(&self, id: &str, secret: &str) -> Result<()> {
        let path = self.path(id)?;
        fs::create_dir_all(&self.0)?;
        let mut file = tempfile::NamedTempFile::new_in(&self.0)?;
        file.write_all(secret.as_bytes())?;
        file.as_file().sync_all()?;
        file.persist(path)?;
        Ok(())
    }
    fn delete(&self, id: &str) -> Result<()> {
        match fs::remove_file(self.path(id)?) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};

    const ID: &str = "12345678-1234-1234-1234-123456789abc";

    fn fixture() -> (tempfile::TempDir, FileCredentials) {
        let root = tempfile::tempdir().unwrap();
        let store = FileCredentials(root.path().join("profile/credentials"));
        (root, store)
    }

    fn assert_rejected(store: &FileCredentials, id: &str) {
        assert!(store.get(id).is_err());
        let error = store.set(id, "sensitive-value").unwrap_err();
        assert!(!format!("{error:?}").contains("sensitive-value"));
        assert!(store.delete(id).is_err());
    }

    #[test]
    fn preparing_only_creates_a_private_directory_and_deletion_is_idempotent() {
        let (_root, store) = fixture();
        store.delete(ID).unwrap();
        assert!(store.get(ID).is_err());
        assert!(!store.0.exists());
        store.prepare().unwrap();
        assert_eq!(fs::metadata(&store.0).unwrap().mode() & 0o777, 0o700);
        assert_eq!(fs::read_dir(&store.0).unwrap().count(), 0);
        store.delete(ID).unwrap();
        store.set(ID, "first").unwrap();
        store.set(ID, "second").unwrap();
        assert_eq!(store.get(ID).unwrap(), "second");
        assert_eq!(
            fs::metadata(store.0.join(ID)).unwrap().mode() & 0o777,
            0o600
        );
        assert_eq!(fs::read_dir(&store.0).unwrap().count(), 1);
        store.delete(ID).unwrap();
        store.delete(ID).unwrap();
        assert_eq!(fs::read_dir(&store.0).unwrap().count(), 0);
    }

    #[test]
    fn invalid_ids_do_not_create_files_or_directories() {
        let (_root, store) = fixture();
        for id in [
            "../escape",
            "/absolute",
            ".",
            "a/b",
            &format!("urn:uuid:{ID}"),
        ] {
            assert_rejected(&store, id);
        }
        assert!(!store.0.exists());
    }

    #[test]
    fn a_corrupt_token_never_appears_in_an_error() {
        let (_root, store) = fixture();
        store.set(ID, "original").unwrap();
        fs::write(store.0.join(ID), b"sensitive-value\xff").unwrap();
        let error = store.get(ID).unwrap_err();
        assert!(!format!("{error:?}").contains("sensitive-value"));
    }

    #[test]
    fn refuses_insecure_permissions_without_changing_existing_paths() {
        let (_root, store) = fixture();
        store.set(ID, "original").unwrap();
        let file = store.0.join(ID);
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        assert_rejected(&store, ID);
        assert_eq!(fs::metadata(&file).unwrap().mode() & 0o777, 0o644);
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        fs::set_permissions(&store.0, fs::Permissions::from_mode(0o750)).unwrap();
        assert!(store.prepare().is_err());
        assert_rejected(&store, ID);
        assert_eq!(fs::metadata(&store.0).unwrap().mode() & 0o777, 0o750);
        assert_eq!(fs::read_to_string(file).unwrap(), "original");
    }

    #[test]
    fn refuses_a_symlinked_directory_even_with_a_trailing_separator() {
        let (root, store) = fixture();
        store.set(ID, "original").unwrap();
        let alias = root.path().join("alias");
        symlink(&store.0, &alias).unwrap();
        let linked = FileCredentials(alias.join(""));
        assert!(linked.prepare().is_err());
        assert_rejected(&linked, ID);
        assert_eq!(store.get(ID).unwrap(), "original");
    }

    #[test]
    fn refuses_symlinks_hard_links_and_non_regular_files() {
        let (root, store) = fixture();
        store.set(ID, "original").unwrap();
        let file = store.0.join(ID);
        let original = root.path().join("original");
        fs::rename(&file, &original).unwrap();
        symlink(&original, &file).unwrap();
        assert_rejected(&store, ID);
        assert!(file.is_symlink());
        fs::remove_file(&file).unwrap();
        fs::hard_link(&original, &file).unwrap();
        assert_rejected(&store, ID);
        fs::remove_file(&file).unwrap();
        fs::create_dir(&file).unwrap();
        assert_rejected(&store, ID);
        assert_eq!(fs::read_to_string(original).unwrap(), "original");
    }
}
