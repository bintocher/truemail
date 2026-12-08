use super::INSTALLATION_DATABASE_FILES;
use super::blobs::is_hex_name;
use super::send_receipts::{RECEIPT_DIR, owned_receipt_name};
use crate::{Error, Result};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

#[cfg(windows)]
use super::{encrypted_options, has_plaintext_sqlite_header};
#[cfg(windows)]
use crate::crypto::{DatabaseKey, delete_credential, remove_installation_keys};
#[cfg(windows)]
use sqlx::{Connection, SqliteConnection, sqlite::SqliteConnectOptions};

#[cfg(windows)]
pub async fn remove_installation_data(path: &Path) -> Result<()> {
    let files = ArchiveFiles::prepare(path)?;
    let root = files.root.clone();
    let credentials = archive_credentials(&files.root).await?;
    let reserved = files.reserve_deletion()?;
    for credential in credentials {
        delete_credential(&credential)?;
    }
    files.erase_files()?;
    drop(reserved);
    files.remove_directories()?;
    remove_installation_keys()?;
    if let Err(error) = remove_empty_directory(root) {
        tracing::warn!(
            code = error.code(),
            "не удалось удалить пустой каталог архива"
        );
    }
    Ok(())
}

#[cfg(windows)]
async fn archive_credentials(root: &Path) -> Result<Vec<String>> {
    let primary = root.join("truemail.db");
    let backup = root.join("truemail.db.plaintext.migrating");
    let path = if primary.try_exists()? {
        primary
    } else if backup.try_exists()? {
        backup
    } else {
        return Ok(Vec::new());
    };
    let options = if has_plaintext_sqlite_header(&path)? {
        SqliteConnectOptions::new().filename(&path)
    } else {
        encrypted_options(&path, &DatabaseKey::open()?, false)
    };
    let mut db = SqliteConnection::connect_with(&options.read_only(true)).await?;
    let names: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM sqlite_master WHERE type='table' AND name IN ('accounts','api_clients')",
    )
    .fetch_all(&mut db)
    .await?;
    let mut credentials = Vec::new();
    for table in names {
        let query = match table.as_str() {
            "accounts" => "SELECT secret_ref FROM accounts WHERE secret_ref IS NOT NULL",
            "api_clients" => "SELECT token_ref FROM api_clients",
            _ => continue,
        };
        credentials.extend(
            sqlx::query_scalar::<_, String>(query)
                .fetch_all(&mut db)
                .await?,
        );
    }
    db.close().await?;
    credentials.sort_unstable();
    credentials.dedup();
    Ok(credentials)
}

struct ArchiveFiles {
    root: PathBuf,
    files: Vec<PathBuf>,
    directories: Vec<PathBuf>,
}

impl ArchiveFiles {
    fn prepare(path: &Path) -> Result<Self> {
        if !path.is_absolute() {
            return Err(Error::Other("Требуется абсолютный путь к хранилищу".into()));
        }
        let root = path.canonicalize()?;
        let mut archive = Self {
            root,
            files: Vec::new(),
            directories: Vec::new(),
        };
        let blobs = archive.root.join("blobs");
        if expect_entry(&blobs, true)? {
            let receipts = blobs.join(RECEIPT_DIR);
            if expect_entry(&receipts, true)? {
                for entry in fs::read_dir(&receipts)? {
                    let entry = entry?;
                    if entry.file_name().to_str().is_some_and(owned_receipt_name) {
                        expect_entry(&entry.path(), false)?;
                        archive.files.push(entry.path());
                    }
                }
                archive.directories.push(receipts);
            }
            for entry in fs::read_dir(&blobs)? {
                let entry = entry?;
                let prefix = entry.file_name();
                if !prefix.to_str().is_some_and(|name| is_hex_name(name, 2)) {
                    continue;
                }
                let shard = entry.path();
                expect_entry(&shard, true)?;
                for file in fs::read_dir(&shard)? {
                    let file = file?;
                    if file
                        .file_name()
                        .to_str()
                        .is_some_and(|name| is_hex_name(name, 46))
                    {
                        expect_entry(&file.path(), false)?;
                        archive.files.push(file.path());
                    }
                }
                archive.directories.push(shard);
            }
            archive.directories.push(blobs);
        }
        for name in INSTALLATION_DATABASE_FILES.iter().rev() {
            let file = archive.root.join(name);
            if expect_entry(&file, false)? {
                archive.files.push(file);
            }
        }
        Ok(archive)
    }

    #[cfg(windows)]
    fn reserve_deletion(&self) -> Result<Vec<fs::File>> {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            DELETE, FILE_FLAG_BACKUP_SEMANTICS, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE,
            FILE_SHARE_READ, FILE_SHARE_WRITE,
        };

        self.files
            .iter()
            .map(|path| (path, false))
            .chain(self.directories.iter().map(|path| (path, true)))
            .map(|(path, directory)| {
                let mut options = fs::OpenOptions::new();
                options
                    .access_mode(DELETE | FILE_READ_ATTRIBUTES)
                    .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE);
                if directory {
                    options.custom_flags(FILE_FLAG_BACKUP_SEMANTICS);
                }
                let file = options.open(path)?;
                if !directory && file.metadata()?.permissions().readonly() {
                    return Err(std::io::Error::from(ErrorKind::PermissionDenied).into());
                }
                Ok(file)
            })
            .collect()
    }

    fn erase_files(&self) -> Result<()> {
        for file in &self.files {
            if let Err(error) = fs::remove_file(file)
                && error.kind() != ErrorKind::NotFound
            {
                return Err(error.into());
            }
        }
        Ok(())
    }

    fn remove_directories(self) -> Result<()> {
        for directory in self.directories {
            remove_empty_directory(directory)?;
        }
        Ok(())
    }
}

fn remove_empty_directory(directory: PathBuf) -> Result<()> {
    match fs::remove_dir(directory) {
        Ok(()) => Ok(()),
        Err(error)
            if matches!(
                error.kind(),
                ErrorKind::DirectoryNotEmpty | ErrorKind::NotFound
            ) =>
        {
            Ok(())
        }
        Err(error) => Err(error.into()),
    }
}

fn expect_entry(path: &Path, directory: bool) -> Result<bool> {
    let metadata = match path.symlink_metadata() {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    #[cfg(windows)]
    let redirected = {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & 0x400 != 0
    };
    #[cfg(not(windows))]
    let redirected = metadata.is_symlink();
    if redirected || (directory && !metadata.is_dir()) || (!directory && !metadata.is_file()) {
        return Err(Error::Other(
            "Обнаружена ссылка или неожиданный тип элемента хранилища".into(),
        ));
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archive_cleanup_leaves_other_files_in_the_selected_directory() {
        let root =
            std::env::temp_dir().join(format!("truemail-uninstall-{}", uuid::Uuid::new_v4()));
        let shard = root.join("blobs/bb");
        fs::create_dir_all(&shard).unwrap();
        fs::write(shard.join("c".repeat(46)), b"sample").unwrap();
        fs::write(shard.join("keep.txt"), b"owner file").unwrap();
        fs::write(root.join("truemail.db"), b"sample").unwrap();
        fs::write(root.join("keep.txt"), b"owner file").unwrap();
        let archive = ArchiveFiles::prepare(&root).unwrap();
        archive.erase_files().unwrap();
        archive.remove_directories().unwrap();
        assert!(!root.join("truemail.db").exists());
        assert!(!shard.join("c".repeat(46)).exists());
        assert!(root.join("keep.txt").is_file());
        assert!(shard.join("keep.txt").is_file());
        let _ = fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn archive_cleanup_never_follows_a_link_from_the_blob_directory() {
        let root =
            std::env::temp_dir().join(format!("truemail-uninstall-{}", uuid::Uuid::new_v4()));
        let path = root.join("archive");
        let unrelated = root.join("other");
        fs::create_dir_all(path.join("blobs")).unwrap();
        fs::create_dir(&unrelated).unwrap();
        let other_file = unrelated.join("c".repeat(46));
        fs::write(&other_file, b"sample").unwrap();
        std::os::unix::fs::symlink(&unrelated, path.join("blobs/bb")).unwrap();
        assert!(ArchiveFiles::prepare(&path).is_err());
        assert!(other_file.is_file());
        let _ = fs::remove_dir_all(root);
    }
}
