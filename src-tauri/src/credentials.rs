// SPDX-License-Identifier: GPL-3.0-or-later

//! Credential backends are deliberately separate from SQLite. Desktop builds
//! use the operating-system keychain; headless builds encrypt credentials with
//! a key from `MYBREWFOLIO_SYNC_CREDENTIAL_KEY_FILE` or a generated `state.key`
//! in the data directory by default.

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::Mutex,
};

use base64::{engine::general_purpose::STANDARD, Engine};
use chacha20poly1305::{
    aead::{Aead, KeyInit, OsRng},
    XChaCha20Poly1305, XNonce,
};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::{model::OAuthTokens, store::StoreError};

pub trait CredentialStore: Send + Sync {
    fn save_tokens(&self, tokens: &OAuthTokens) -> Result<(), StoreError>;
    fn tokens(&self) -> Result<Option<OAuthTokens>, StoreError>;
    fn delete_tokens(&self) -> Result<(), StoreError>;
    fn save_pending_device_authorization(&self, value: &str) -> Result<(), StoreError>;
    fn pending_device_authorization(&self) -> Result<Option<String>, StoreError>;
    fn delete_pending_device_authorization(&self) -> Result<(), StoreError>;
}

#[cfg(feature = "desktop")]
pub struct KeyringCredentialStore;

#[cfg(feature = "desktop")]
impl KeyringCredentialStore {
    const SERVICE: &str = if cfg!(debug_assertions) {
        "com.mybrewfolio.sync.dev"
    } else {
        "com.mybrewfolio.sync"
    };

    fn entry() -> Result<keyring::Entry, StoreError> {
        keyring::Entry::new(Self::SERVICE, "oauth-tokens").map_err(|_| StoreError::Keychain)
    }

    fn pending_entry() -> Result<keyring::Entry, StoreError> {
        keyring::Entry::new(Self::SERVICE, "oauth-device-pending").map_err(|_| StoreError::Keychain)
    }
}

#[cfg(feature = "desktop")]
impl CredentialStore for KeyringCredentialStore {
    fn save_tokens(&self, tokens: &OAuthTokens) -> Result<(), StoreError> {
        let value = Zeroizing::new(
            serde_json::to_string(tokens).map_err(|_| StoreError::InvalidCredentials)?,
        );
        Self::entry()?
            .set_password(&value)
            .map_err(|_| StoreError::Keychain)
    }

    fn tokens(&self) -> Result<Option<OAuthTokens>, StoreError> {
        match Self::entry()?.get_password() {
            Ok(value) => {
                let value = Zeroizing::new(value);
                serde_json::from_str(&value)
                    .map(Some)
                    .map_err(|_| StoreError::InvalidCredentials)
            }
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(_) => Err(StoreError::Keychain),
        }
    }

    fn delete_tokens(&self) -> Result<(), StoreError> {
        match Self::entry()?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(_) => Err(StoreError::Keychain),
        }
    }

    fn save_pending_device_authorization(&self, value: &str) -> Result<(), StoreError> {
        Self::pending_entry()?
            .set_password(value)
            .map_err(|_| StoreError::Keychain)
    }

    fn pending_device_authorization(&self) -> Result<Option<String>, StoreError> {
        match Self::pending_entry()?.get_password() {
            Ok(value) => Ok(Some(value)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(_) => Err(StoreError::Keychain),
        }
    }

    fn delete_pending_device_authorization(&self) -> Result<(), StoreError> {
        match Self::pending_entry()?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(_) => Err(StoreError::Keychain),
        }
    }
}

pub struct EncryptedFileCredentialStore {
    path: PathBuf,
    cipher: XChaCha20Poly1305,
    lock: Mutex<()>,
}

#[derive(Default, Serialize, Deserialize)]
struct CredentialEnvelope {
    tokens: Option<OAuthTokens>,
    pending_device_authorization: Option<String>,
}

#[cfg(unix)]
fn open_private_new(path: &Path) -> std::io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut options = fs::OpenOptions::new();
    options
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW);
    options.open(path)
}

#[cfg(not(unix))]
fn open_private_new(path: &Path) -> std::io::Result<fs::File> {
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
}

#[cfg(unix)]
struct FileLockGuard {
    _file: fs::File,
}

#[cfg(unix)]
impl FileLockGuard {
    fn acquire(path: &Path) -> Result<Self, StoreError> {
        use std::os::unix::fs::OpenOptionsExt;
        use std::os::unix::io::AsRawFd;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|_| StoreError::InvalidCredentials)?;
        }
        let lock_path = path.with_extension("lock");
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&lock_path)
            .map_err(|_| StoreError::InvalidCredentials)?;
        let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
        if result != 0 {
            return Err(StoreError::InvalidCredentials);
        }
        Ok(Self { _file: file })
    }
}

impl EncryptedFileCredentialStore {
    /// Generate a private key once. Never replace a missing key for existing credentials.
    pub fn initialize_key(data: &Path) -> Result<std::path::PathBuf, StoreError> {
        let path = data.join("state.key");
        if fs::symlink_metadata(&path).is_ok() {
            Self::from_key_file(data.join("credentials.enc"), &path)?;
            return Ok(path);
        }
        if fs::symlink_metadata(data.join("credentials.enc")).is_ok() {
            return Err(StoreError::InvalidCredentials);
        }
        fs::create_dir_all(data).map_err(|_| StoreError::InvalidCredentials)?;
        let temporary = data.join(format!("state.{}.tmp", Uuid::new_v4()));
        let mut key = Zeroizing::new([0u8; 32]);
        OsRng.fill_bytes(&mut *key);
        let write_result = (|| -> std::io::Result<()> {
            let mut file = open_private_new(&temporary)?;
            file.write_all(&*key)?;
            file.sync_all()?;
            Ok(())
        })();
        if write_result.is_err() {
            let _ = fs::remove_file(&temporary);
            return Err(StoreError::InvalidCredentials);
        }
        let link_result = fs::hard_link(&temporary, &path);
        let _ = fs::remove_file(&temporary);
        match link_result {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(_) => return Err(StoreError::InvalidCredentials),
        }
        Self::from_key_file(data.join("credentials.enc"), &path)?;
        Ok(path)
    }

    /// `key_path` contains either exactly 32 raw bytes or their base64 form.
    pub fn from_key_file(path: impl Into<PathBuf>, key_path: &Path) -> Result<Self, StoreError> {
        let metadata =
            fs::symlink_metadata(key_path).map_err(|_| StoreError::InvalidCredentials)?;
        if metadata.file_type().is_symlink() || !metadata.file_type().is_file() {
            return Err(StoreError::InvalidCredentials);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = metadata.permissions().mode();
            if mode & 0o077 != 0 {
                eprintln!(
                    "Warning: credential key file has overly permissive permissions ({:o}); restrict it to 0600.",
                    mode & 0o777
                );
            }
        }
        let bytes = Zeroizing::new(fs::read(key_path).map_err(|_| StoreError::InvalidCredentials)?);
        let key_vec = if bytes.len() == 32 {
            Zeroizing::new(bytes.as_slice().to_vec())
        } else {
            let trimmed =
                Zeroizing::new(String::from_utf8_lossy(&bytes).trim().as_bytes().to_vec());
            Zeroizing::new(
                STANDARD
                    .decode(trimmed.as_slice())
                    .map_err(|_| StoreError::InvalidCredentials)?,
            )
        };
        let key = Zeroizing::new(
            <[u8; 32]>::try_from(key_vec.as_slice()).map_err(|_| StoreError::InvalidCredentials)?,
        );
        Ok(Self {
            path: path.into(),
            cipher: XChaCha20Poly1305::new((&*key).into()),
            lock: Mutex::new(()),
        })
    }

    fn with_lock<T>(
        &self,
        action: impl FnOnce() -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        let _guard = self
            .lock
            .lock()
            .map_err(|_| StoreError::InvalidCredentials)?;
        #[cfg(unix)]
        let _file_lock = FileLockGuard::acquire(&self.path)?;
        action()
    }

    fn write_private(&self, bytes: &[u8]) -> Result<(), StoreError> {
        let parent = self
            .path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent).map_err(|_| StoreError::InvalidCredentials)?;
        let temporary = parent.join(format!("credentials.{}.tmp", Uuid::new_v4()));
        let write_result = (|| -> std::io::Result<()> {
            let mut file = open_private_new(&temporary)?;
            file.write_all(bytes)?;
            file.sync_all()?;
            Ok(())
        })();
        if write_result.is_err() {
            let _ = fs::remove_file(&temporary);
            return Err(StoreError::InvalidCredentials);
        }
        if fs::rename(&temporary, &self.path).is_err() {
            let _ = fs::remove_file(&temporary);
            return Err(StoreError::InvalidCredentials);
        }
        Ok(())
    }

    fn read_envelope(&self) -> Result<CredentialEnvelope, StoreError> {
        let bytes = match fs::read(&self.path) {
            Ok(value) => value,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(CredentialEnvelope::default())
            }
            Err(_) => return Err(StoreError::InvalidCredentials),
        };
        if bytes.len() < 24 {
            return Err(StoreError::InvalidCredentials);
        }
        let (nonce, ciphertext) = bytes.split_at(24);
        let plaintext = Zeroizing::new(
            self.cipher
                .decrypt(XNonce::from_slice(nonce), ciphertext)
                .map_err(|_| StoreError::InvalidCredentials)?,
        );
        serde_json::from_slice(&plaintext).map_err(|_| StoreError::InvalidCredentials)
    }

    fn write_envelope(&self, envelope: &CredentialEnvelope) -> Result<(), StoreError> {
        let plaintext = Zeroizing::new(
            serde_json::to_vec(envelope).map_err(|_| StoreError::InvalidCredentials)?,
        );
        let mut nonce = [0_u8; 24];
        OsRng.fill_bytes(&mut nonce);
        let ciphertext = self
            .cipher
            .encrypt(XNonce::from_slice(&nonce), plaintext.as_slice())
            .map_err(|_| StoreError::InvalidCredentials)?;
        let mut encoded = nonce.to_vec();
        encoded.extend(ciphertext);
        self.write_private(&encoded)
    }
}

impl CredentialStore for EncryptedFileCredentialStore {
    fn save_tokens(&self, tokens: &OAuthTokens) -> Result<(), StoreError> {
        self.with_lock(|| {
            let mut envelope = self.read_envelope()?;
            envelope.tokens = Some(tokens.clone());
            self.write_envelope(&envelope)
        })
    }

    fn tokens(&self) -> Result<Option<OAuthTokens>, StoreError> {
        self.with_lock(|| Ok(self.read_envelope()?.tokens))
    }

    fn delete_tokens(&self) -> Result<(), StoreError> {
        self.with_lock(|| {
            let mut envelope = self.read_envelope()?;
            envelope.tokens = None;
            self.write_envelope(&envelope)
        })
    }

    fn save_pending_device_authorization(&self, value: &str) -> Result<(), StoreError> {
        self.with_lock(|| {
            let mut envelope = self.read_envelope()?;
            envelope.pending_device_authorization = Some(value.to_string());
            self.write_envelope(&envelope)
        })
    }

    fn pending_device_authorization(&self) -> Result<Option<String>, StoreError> {
        self.with_lock(|| Ok(self.read_envelope()?.pending_device_authorization))
    }

    fn delete_pending_device_authorization(&self) -> Result<(), StoreError> {
        self.with_lock(|| {
            let mut envelope = self.read_envelope()?;
            envelope.pending_device_authorization = None;
            self.write_envelope(&envelope)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{CredentialStore, EncryptedFileCredentialStore};
    use crate::model::OAuthTokens;
    use base64::{engine::general_purpose::STANDARD, Engine};

    #[test]
    fn generated_key_survives_reopen_and_never_replaces_a_lost_key() {
        let directory = tempfile::tempdir().unwrap();
        let key = EncryptedFileCredentialStore::initialize_key(directory.path()).unwrap();
        let original = std::fs::read(&key).unwrap();
        assert_eq!(original.len(), 32);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&key).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let store = EncryptedFileCredentialStore::from_key_file(
            directory.path().join("credentials.enc"),
            &key,
        )
        .unwrap();
        store
            .save_tokens(&OAuthTokens {
                access_token: "test-access".into(),
                refresh_token: Some("test-refresh".into()),
                expires_at: i64::MAX,
            })
            .unwrap();
        EncryptedFileCredentialStore::initialize_key(directory.path()).unwrap();
        assert_eq!(std::fs::read(&key).unwrap(), original);
        assert_eq!(store.tokens().unwrap().unwrap().access_token, "test-access");
        std::fs::remove_file(&key).unwrap();
        assert!(EncryptedFileCredentialStore::initialize_key(directory.path()).is_err());
        assert!(!key.exists());
    }

    #[test]
    fn encrypted_file_never_contains_token_text() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let key = directory.path().join("key");
        std::fs::write(&key, [7_u8; 32]).expect("key written");
        let path = directory.path().join("credentials.enc");
        let store = EncryptedFileCredentialStore::from_key_file(&path, &key).expect("store opens");
        store
            .save_tokens(&OAuthTokens {
                access_token: "secret-access-token".into(),
                refresh_token: None,
                expires_at: 1,
            })
            .expect("saved");
        assert!(
            !String::from_utf8_lossy(&std::fs::read(&path).expect("read"))
                .contains("secret-access-token")
        );
        assert_eq!(
            store.tokens().expect("read").expect("token").access_token,
            "secret-access-token"
        );
    }

    #[test]
    fn encrypted_store_keeps_tokens_and_pairing_state_independent() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let key = directory.path().join("key");
        std::fs::write(&key, [9_u8; 32]).expect("key written");
        let path = directory.path().join("credentials.enc");
        let store = EncryptedFileCredentialStore::from_key_file(&path, &key).expect("store opens");
        let tokens = OAuthTokens {
            access_token: "access".into(),
            refresh_token: Some("refresh".into()),
            expires_at: 42,
        };

        assert!(store.tokens().expect("empty tokens").is_none());
        store.save_tokens(&tokens).expect("tokens saved");
        store
            .save_pending_device_authorization("pairing-state")
            .expect("pairing state saved");
        assert_eq!(
            store
                .tokens()
                .expect("tokens read")
                .as_ref()
                .map(|value| &value.access_token),
            Some(&"access".into())
        );
        assert_eq!(
            store
                .pending_device_authorization()
                .expect("pairing state read"),
            Some("pairing-state".into())
        );

        store.delete_tokens().expect("tokens deleted");
        assert!(store.tokens().expect("empty tokens").is_none());
        assert_eq!(
            store
                .pending_device_authorization()
                .expect("pairing state retained"),
            Some("pairing-state".into())
        );
        store
            .delete_pending_device_authorization()
            .expect("pairing state deleted");
        assert_eq!(
            store
                .pending_device_authorization()
                .expect("empty pairing state"),
            None
        );
    }

    #[test]
    fn accepts_base64_key_files_but_rejects_invalid_or_tampered_credentials() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let key = directory.path().join("key.b64");
        std::fs::write(&key, STANDARD.encode([3_u8; 32])).expect("base64 key written");
        let path = directory.path().join("credentials.enc");
        let store = EncryptedFileCredentialStore::from_key_file(&path, &key).expect("store opens");
        store
            .save_pending_device_authorization("pending")
            .expect("pending authorization saved");
        assert_eq!(
            store
                .pending_device_authorization()
                .expect("pending authorization read"),
            Some("pending".into())
        );

        std::fs::write(&path, [0_u8; 24]).expect("tampered file written");
        assert!(store.pending_device_authorization().is_err());

        let invalid_key = directory.path().join("invalid-key");
        std::fs::write(&invalid_key, "not a credential key").expect("invalid key written");
        assert!(EncryptedFileCredentialStore::from_key_file(path, &invalid_key).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn credential_file_is_written_for_its_owner_only() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().expect("temporary directory");
        let key = directory.path().join("key");
        std::fs::write(&key, [4_u8; 32]).expect("key written");
        let path = directory.path().join("credentials.enc");
        let store = EncryptedFileCredentialStore::from_key_file(&path, &key).expect("store opens");
        store
            .save_pending_device_authorization("pending")
            .expect("pending authorization saved");

        assert_eq!(
            std::fs::metadata(path)
                .expect("credential file metadata")
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
}
