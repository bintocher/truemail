//! Зашифрованный blob-store для тел писем, вложений и оригиналов vCard/iCalendar.
//! Файлы получают случайные непрогнозируемые имена; содержимое зашифровано,
//! а ссылка криптографически привязана к ciphertext через AEAD AAD.

use crate::Result;
use crate::crypto::StorageCrypto;
use rand::Rng as _;
use std::{
    collections::HashSet,
    path::PathBuf,
    sync::{Arc, Mutex},
};

#[derive(Clone)]
pub struct BlobStore {
    root: PathBuf,
    crypto: Arc<StorageCrypto>,
    startup_writes: Arc<Mutex<Option<HashSet<String>>>>,
}

impl BlobStore {
    pub(super) fn receipt_dir(&self) -> PathBuf {
        self.root.join(super::send_receipts::RECEIPT_DIR)
    }
    pub fn new(root: PathBuf, crypto: Arc<StorageCrypto>) -> Result<Self> {
        std::fs::create_dir_all(&root)?;
        Ok(Self {
            root,
            crypto,
            startup_writes: Arc::new(Mutex::new(None)),
        })
    }

    pub(crate) fn track_startup_writes(&self) {
        *self
            .startup_writes
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(HashSet::new());
    }

    pub(super) fn startup_references(&self) -> Result<Vec<String>> {
        let files = self.references();
        let created = self
            .startup_writes
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        Ok(match created {
            Some(created) => files?
                .into_iter()
                .filter(|file| !created.contains(file))
                .collect(),
            None => Vec::new(),
        })
    }

    /// Сохранить данные, вернуть случайную относительную ссылку.
    pub fn put(&self, data: &[u8]) -> Result<String> {
        loop {
            let reference = random_reference();
            let (dir, file) = reference.split_once('/').expect("valid blob reference");
            let dir_path = self.root.join(dir);
            std::fs::create_dir_all(&dir_path)?;
            let encrypted = self.crypto.encrypt_with_aad(data, reference.as_bytes())?;
            if let Some(created) = self
                .startup_writes
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .as_mut()
            {
                created.insert(reference.clone());
            }
            let path = dir_path.join(file);
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(mut target) => {
                    use std::io::Write as _;
                    let result = target
                        .write_all(&encrypted)
                        .and_then(|_| target.sync_data());
                    drop(target);
                    if let Err(error) = result {
                        let _ = std::fs::remove_file(&path);
                        return Err(error.into());
                    }
                    return Ok(reference);
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error.into()),
            }
        }
    }

    /// Прочитать и расшифровать данные по ссылке.
    pub fn get(&self, reference: &str) -> Result<Vec<u8>> {
        let enc = std::fs::read(self.reference_path(reference)?)?;
        self.crypto.decrypt_with_aad(&enc, reference.as_bytes())
    }

    /// Удалить blob.
    pub fn remove(&self, reference: &str) -> Result<()> {
        if let Err(error) = std::fs::remove_file(self.reference_path(reference)?)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            return Err(error.into());
        }
        Ok(())
    }

    pub fn clear(&self) -> Result<()> {
        if self.root.exists() {
            std::fs::remove_dir_all(&self.root)?;
        }
        std::fs::create_dir_all(&self.root)?;
        Ok(())
    }

    pub fn references(&self) -> Result<Vec<String>> {
        let mut references = Vec::new();
        if !self.root.exists() {
            return Ok(references);
        }
        for directory in std::fs::read_dir(&self.root)? {
            let directory = directory?;
            if !directory.file_type()?.is_dir() {
                continue;
            }
            let prefix = directory.file_name().to_string_lossy().into_owned();
            for file in std::fs::read_dir(directory.path())? {
                let file = file?;
                if file.file_type()?.is_file() {
                    let reference = format!("{prefix}/{}", file.file_name().to_string_lossy());
                    if valid_reference(&reference) {
                        references.push(reference);
                    }
                }
            }
        }
        Ok(references)
    }

    pub fn exists(&self, reference: &str) -> bool {
        self.reference_path(reference)
            .is_ok_and(|path| path.is_file())
    }

    fn reference_path(&self, reference: &str) -> Result<PathBuf> {
        if !valid_reference(reference) {
            return Err(crate::Error::Other(
                "Некорректная ссылка на файл хранилища".into(),
            ));
        }
        Ok(self.root.join(reference))
    }
}

fn valid_reference(reference: &str) -> bool {
    reference
        .split_once('/')
        .is_some_and(|(directory, file)| is_hex_name(directory, 2) && is_hex_name(file, 46))
}

pub(super) fn is_hex_name(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|byte| matches!(byte,b'0'..=b'9' | b'a'..=b'f'))
}

fn random_reference() -> String {
    let mut random = [0_u8; 24];
    rand::rng().fill_bytes(&mut random);
    let mut encoded = String::with_capacity(48);
    use std::fmt::Write as _;
    for byte in random {
        write!(&mut encoded, "{byte:02x}").expect("write to String");
    }
    format!("{}/{}", &encoded[..2], &encoded[2..])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_store() -> (BlobStore, PathBuf) {
        let root = std::env::temp_dir().join(format!("truemail-blobs-{}", uuid::Uuid::new_v4()));
        let crypto = Arc::new(StorageCrypto::from_key([7_u8; 32]));
        (
            BlobStore::new(root.clone(), crypto).expect("blob store"),
            root,
        )
    }

    #[test]
    fn equal_plaintexts_get_unrelated_names_and_round_trip() {
        let (store, root) = test_store();
        let first = store.put(b"same message").expect("first blob");
        let second = store.put(b"same message").expect("second blob");
        assert_ne!(first, second);
        assert_eq!(store.get(&first).expect("read first"), b"same message");
        assert_eq!(store.get(&second).expect("read second"), b"same message");
        std::fs::remove_dir_all(root).expect("cleanup");
    }

    #[test]
    fn ciphertext_cannot_be_moved_to_another_reference() {
        let (store, root) = test_store();
        let first = store.put(b"first").expect("first blob");
        let second = store.put(b"second").expect("second blob");
        std::fs::copy(root.join(&first), root.join(&second)).expect("replace ciphertext");
        assert!(store.get(&second).is_err());
        std::fs::remove_dir_all(root).expect("cleanup");
    }

    #[test]
    fn file_operations_accept_only_generated_reference_shapes() {
        let (store, root) = test_store();
        let reference = store.put(b"message").unwrap();
        assert!(store.exists(&reference));
        assert!(store.get("blob.txt").is_err());
        assert!(store.remove("ab/sample").is_err());
        assert!(!store.exists("ab/sample"));
        assert_eq!(store.get(&reference).unwrap(), b"message");
        let _ = std::fs::remove_dir_all(root);
    }
}
