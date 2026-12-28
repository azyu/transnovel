use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fmt;

/// Keychain service name; matches the bundle identifier in `tauri.conf.json`.
const SERVICE: &str = "com.azyu.noveltr";

/// Failure of the operating system credential store.
///
/// The messages never include the stored secret or the platform error text, because both reach
/// user-facing errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialStoreError {
    /// The store is locked, access was denied, or the platform store failed.
    Unavailable,
    /// A write reported success, but reading it back did not return the written value.
    VerificationFailed,
    /// The secret exceeds the platform limit (Windows Credential Manager: 2,560 bytes).
    TooLong,
    /// A delete reported success, but the store still returns the entry.
    DeleteNotConfirmed,
    /// The store rejected or returned malformed data.
    Invalid,
}

impl fmt::Display for CredentialStoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::Unavailable => {
                "운영체제 보안 저장소에 접근할 수 없습니다. 키체인 잠금을 해제하거나 접근을 허용한 뒤 다시 시도해주세요."
            }
            Self::VerificationFailed => {
                "운영체제 보안 저장소에 인증 정보를 저장하지 못했습니다. 다시 시도해주세요."
            }
            Self::TooLong => "인증 정보가 운영체제 보안 저장소의 크기 제한을 넘습니다.",
            Self::DeleteNotConfirmed => {
                "운영체제 보안 저장소에서 인증 정보를 삭제하지 못했습니다. 다시 시도해주세요."
            }
            Self::Invalid => "운영체제 보안 저장소의 인증 정보를 읽을 수 없습니다. 다시 로그인해주세요.",
        };
        f.write_str(message)
    }
}

pub trait CredentialStore: Send + Sync {
    fn get(&self, account: &str) -> Result<Option<String>, CredentialStoreError>;
    fn set(&self, account: &str, secret: &str) -> Result<(), CredentialStoreError>;
    /// Deleting an absent entry succeeds.
    fn delete(&self, account: &str) -> Result<(), CredentialStoreError>;
}

/// Writes `secret` and confirms that the store returns it, so callers can remove other copies.
pub fn set_verified(
    store: &dyn CredentialStore,
    account: &str,
    secret: &str,
) -> Result<(), CredentialStoreError> {
    store.set(account, secret)?;
    match store.get(account)? {
        Some(stored) if stored == secret => Ok(()),
        _ => Err(CredentialStoreError::VerificationFailed),
    }
}

/// Deletes `account` and confirms that the store no longer returns it.
///
/// A keychain delete can report success and keep the item, so callers drop their own references
/// only after this returns `Ok`.
pub fn delete_verified(
    store: &dyn CredentialStore,
    account: &str,
) -> Result<(), CredentialStoreError> {
    store.delete(account)?;
    match store.get(account)? {
        None => Ok(()),
        Some(_) => Err(CredentialStoreError::DeleteNotConfirmed),
    }
}

/// Bytes per chunk entry. Windows Credential Manager allows 2,560 bytes per credential.
const CHUNK_BYTES: usize = 2048;
/// Chunks per slot, so one secret can hold up to 16 KiB.
const MAX_CHUNKS: usize = 8;
const SLOTS: [&str; 2] = ["a", "b"];

/// Points at the slot that holds the current secret. Written last, so it is the commit point.
#[derive(Serialize, Deserialize)]
struct Manifest {
    slot: String,
    chunks: usize,
    sha256: String,
}

fn chunk_account(account: &str, slot: &str, index: usize) -> String {
    format!("{account}:{slot}:{index}")
}

fn digest(secret: &str) -> String {
    hex::encode(Sha256::digest(secret.as_bytes()))
}

fn read_manifest(
    store: &dyn CredentialStore,
    account: &str,
) -> Result<Option<Manifest>, CredentialStoreError> {
    store
        .get(account)?
        .map(|json| serde_json::from_str(&json).map_err(|_| CredentialStoreError::Invalid))
        .transpose()
}

fn split_chunks(secret: &str) -> Vec<&str> {
    let mut chunks = Vec::new();
    let mut rest = secret;
    while !rest.is_empty() {
        let mut end = rest.len().min(CHUNK_BYTES);
        while !rest.is_char_boundary(end) {
            end -= 1;
        }
        let (chunk, tail) = rest.split_at(end);
        chunks.push(chunk);
        rest = tail;
    }
    chunks
}

/// Writes a secret that may not fit in one store entry.
///
/// The chunks go to the slot the manifest does not point to, and each one is read back. The
/// manifest switches slots only after that, so a failure before the switch leaves the previous
/// secret readable.
pub fn write_chunked(
    store: &dyn CredentialStore,
    account: &str,
    secret: &str,
) -> Result<(), CredentialStoreError> {
    let chunks = split_chunks(secret);
    if chunks.len() > MAX_CHUNKS {
        return Err(CredentialStoreError::TooLong);
    }
    let active = match read_manifest(store, account) {
        Ok(manifest) => manifest.map(|m| m.slot),
        Err(CredentialStoreError::Invalid) => None,
        Err(error) => return Err(error),
    };
    let target = if active.as_deref() == Some(SLOTS[0]) {
        SLOTS[1]
    } else {
        SLOTS[0]
    };
    for (index, chunk) in chunks.iter().enumerate() {
        set_verified(store, &chunk_account(account, target, index), chunk)?;
    }
    let manifest = Manifest {
        slot: target.to_string(),
        chunks: chunks.len(),
        sha256: digest(secret),
    };
    let json = serde_json::to_string(&manifest).map_err(|_| CredentialStoreError::Invalid)?;
    set_verified(store, account, &json)?;

    // No manifest points at these chunks any more. A failed delete leaves them in the secure
    // store, and `delete_chunked` removes them at sign-out.
    for slot in SLOTS {
        let first = if slot == target { chunks.len() } else { 0 };
        for index in first..MAX_CHUNKS {
            let _ = store.delete(&chunk_account(account, slot, index));
        }
    }
    Ok(())
}

/// Reads a secret written by [`write_chunked`]. A missing or altered chunk is `Invalid`.
pub fn read_chunked(
    store: &dyn CredentialStore,
    account: &str,
) -> Result<Option<String>, CredentialStoreError> {
    let Some(manifest) = read_manifest(store, account)? else {
        return Ok(None);
    };
    if manifest.chunks > MAX_CHUNKS || !SLOTS.contains(&manifest.slot.as_str()) {
        return Err(CredentialStoreError::Invalid);
    }
    let mut secret = String::new();
    for index in 0..manifest.chunks {
        let chunk = store
            .get(&chunk_account(account, &manifest.slot, index))?
            .ok_or(CredentialStoreError::Invalid)?;
        secret.push_str(&chunk);
    }
    if digest(&secret) != manifest.sha256 {
        return Err(CredentialStoreError::Invalid);
    }
    Ok(Some(secret))
}

/// Deletes a secret written by [`write_chunked`] and confirms each entry is gone.
///
/// The manifest goes first, so a partial failure leaves no readable secret; a retry removes the
/// remaining chunks.
pub fn delete_chunked(
    store: &dyn CredentialStore,
    account: &str,
) -> Result<(), CredentialStoreError> {
    delete_verified(store, account)?;
    for slot in SLOTS {
        for index in 0..MAX_CHUNKS {
            delete_verified(store, &chunk_account(account, slot, index))?;
        }
    }
    Ok(())
}

/// The platform store: macOS Keychain, Windows Credential Manager, Linux kernel keyutils.
///
/// Secrets are stored as UTF-8 bytes. `set_password` stores UTF-16 on Windows, which halves the
/// 2,560-byte credential limit, and a JWT access token can exceed the halved limit.
pub struct KeyringStore;

impl KeyringStore {
    fn entry(account: &str) -> Result<keyring::Entry, CredentialStoreError> {
        keyring::Entry::new(SERVICE, account).map_err(map_keyring_error)
    }
}

impl CredentialStore for KeyringStore {
    fn get(&self, account: &str) -> Result<Option<String>, CredentialStoreError> {
        match Self::entry(account)?.get_secret() {
            Ok(secret) => String::from_utf8(secret)
                .map(Some)
                .map_err(|_| CredentialStoreError::Invalid),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(error) => Err(map_keyring_error(error)),
        }
    }

    fn set(&self, account: &str, secret: &str) -> Result<(), CredentialStoreError> {
        Self::entry(account)?
            .set_secret(secret.as_bytes())
            .map_err(map_keyring_error)
    }

    fn delete(&self, account: &str) -> Result<(), CredentialStoreError> {
        match Self::entry(account)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(error) => Err(map_keyring_error(error)),
        }
    }
}

fn map_keyring_error(error: keyring::Error) -> CredentialStoreError {
    match error {
        keyring::Error::NoStorageAccess(_) | keyring::Error::PlatformFailure(_) => {
            CredentialStoreError::Unavailable
        }
        keyring::Error::TooLong(..) => CredentialStoreError::TooLong,
        _ => CredentialStoreError::Invalid,
    }
}

#[cfg(test)]
pub mod fake {
    use super::{CredentialStore, CredentialStoreError};
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    /// In-memory store with failure switches. Never touches the OS store.
    ///
    /// The entries live in shared backing data, so [`FakeStore::reopen`] gives a fresh client over
    /// the same data, like the OS store after an app restart.
    #[derive(Default)]
    pub struct FakeStore {
        entries: Arc<Mutex<HashMap<String, String>>>,
        /// Every operation fails as `Unavailable`, like a locked keychain.
        pub locked: AtomicBool,
        /// `set` fails as `Unavailable`.
        pub fail_set: AtomicBool,
        /// `set` reports success but stores nothing.
        pub drop_writes: AtomicBool,
        /// `delete` fails as `Unavailable`.
        pub fail_delete: AtomicBool,
        /// `delete` reports success but keeps the entry.
        pub ignore_deletes: AtomicBool,
        /// `set` fails as `TooLong` above this many bytes; 0 means no limit.
        pub max_entry_bytes: AtomicUsize,
        /// `set` fails as `Unavailable` for accounts containing this text.
        pub fail_set_matching: Mutex<Option<String>>,
        /// `delete` fails as `Unavailable` for accounts containing this text.
        pub fail_delete_matching: Mutex<Option<String>>,
        /// Runs once right after `get` reads this account, to step another client in between.
        after_get: Mutex<Option<(String, AfterGet)>>,
    }

    type AfterGet = Box<dyn FnOnce() + Send>;

    impl FakeStore {
        pub fn switch(flag: &AtomicBool, on: bool) {
            flag.store(on, Ordering::SeqCst);
        }

        pub fn matching(slot: &Mutex<Option<String>>, text: Option<&str>) {
            *slot.lock().unwrap() = text.map(str::to_string);
        }

        pub fn after_get(&self, account: &str, hook: impl FnOnce() + Send + 'static) {
            *self.after_get.lock().unwrap() = Some((account.to_string(), Box::new(hook)));
        }

        /// A new client with default switches over the same backing data.
        pub fn reopen(&self) -> FakeStore {
            FakeStore {
                entries: Arc::clone(&self.entries),
                ..FakeStore::default()
            }
        }

        pub fn entry(&self, account: &str) -> Option<String> {
            self.entries.lock().unwrap().get(account).cloned()
        }

        pub fn insert(&self, account: &str, secret: &str) {
            self.entries
                .lock()
                .unwrap()
                .insert(account.to_string(), secret.to_string());
        }

        pub fn is_empty(&self) -> bool {
            self.entries.lock().unwrap().is_empty()
        }

        /// Every stored value, for checks that a secret is or is not stored anywhere.
        pub fn values(&self) -> Vec<(String, String)> {
            let mut values: Vec<_> = self
                .entries
                .lock()
                .unwrap()
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            values.sort();
            values
        }

        fn check_locked(&self) -> Result<(), CredentialStoreError> {
            if self.locked.load(Ordering::SeqCst) {
                Err(CredentialStoreError::Unavailable)
            } else {
                Ok(())
            }
        }

        fn matches(slot: &Mutex<Option<String>>, account: &str) -> bool {
            slot.lock()
                .unwrap()
                .as_deref()
                .is_some_and(|text| account.contains(text))
        }
    }

    impl CredentialStore for FakeStore {
        fn get(&self, account: &str) -> Result<Option<String>, CredentialStoreError> {
            self.check_locked()?;
            let value = self.entry(account);
            let hook = {
                let mut slot = self.after_get.lock().unwrap();
                match slot.as_ref() {
                    Some((target, _)) if target == account => slot.take().map(|(_, hook)| hook),
                    _ => None,
                }
            };
            if let Some(hook) = hook {
                hook();
            }
            Ok(value)
        }

        fn set(&self, account: &str, secret: &str) -> Result<(), CredentialStoreError> {
            self.check_locked()?;
            if self.fail_set.load(Ordering::SeqCst)
                || Self::matches(&self.fail_set_matching, account)
            {
                return Err(CredentialStoreError::Unavailable);
            }
            let max = self.max_entry_bytes.load(Ordering::SeqCst);
            if max > 0 && secret.len() > max {
                return Err(CredentialStoreError::TooLong);
            }
            if !self.drop_writes.load(Ordering::SeqCst) {
                self.insert(account, secret);
            }
            Ok(())
        }

        fn delete(&self, account: &str) -> Result<(), CredentialStoreError> {
            self.check_locked()?;
            if self.fail_delete.load(Ordering::SeqCst)
                || Self::matches(&self.fail_delete_matching, account)
            {
                return Err(CredentialStoreError::Unavailable);
            }
            if !self.ignore_deletes.load(Ordering::SeqCst) {
                self.entries.lock().unwrap().remove(account);
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake::FakeStore;
    use super::*;

    #[test]
    fn set_verified_rejects_a_write_that_does_not_read_back() {
        let store = FakeStore::default();
        FakeStore::switch(&store.drop_writes, true);

        assert_eq!(
            set_verified(&store, "account", "secret-value"),
            Err(CredentialStoreError::VerificationFailed)
        );
    }

    #[test]
    fn keyring_errors_map_to_messages_without_platform_text() {
        let platform = keyring::Error::PlatformFailure("platform detail secret-value".into());
        let error = map_keyring_error(platform);

        assert_eq!(error, CredentialStoreError::Unavailable);
        assert!(!error.to_string().contains("secret-value"));
        assert_eq!(
            map_keyring_error(keyring::Error::BadEncoding(b"secret-value".to_vec())),
            CredentialStoreError::Invalid
        );
        assert_eq!(
            map_keyring_error(keyring::Error::TooLong("secret".to_string(), 2560)),
            CredentialStoreError::TooLong
        );
    }

    /// A synthetic pair at the Windows size: 2,500-byte JWT and 64-byte refresh token.
    fn windows_sized_secret() -> String {
        let jwt = format!("eyJ.{}.sig", "x".repeat(2500 - 8));
        assert_eq!(jwt.len(), 2500);
        serde_json::json!({"access_token": jwt, "refresh_token": "r".repeat(64)}).to_string()
    }

    fn windows_store() -> FakeStore {
        let store = FakeStore::default();
        store
            .max_entry_bytes
            .store(2560, std::sync::atomic::Ordering::SeqCst);
        store
    }

    #[test]
    fn delete_verified_rejects_a_delete_that_leaves_the_entry() {
        let store = FakeStore::default();
        store.insert("account", "secret-value");
        FakeStore::switch(&store.ignore_deletes, true);

        assert!(delete_verified(&store, "account").is_err());
        assert_eq!(store.entry("account").as_deref(), Some("secret-value"));
    }

    #[test]
    fn chunked_secret_fits_the_windows_entry_limit_and_survives_reopen() {
        let store = windows_store();
        let secret = windows_sized_secret();
        assert!(secret.len() > 2560);

        write_chunked(&store, "acct", &secret).expect("chunked write");

        assert_eq!(
            read_chunked(&store, "acct").unwrap().as_deref(),
            Some(secret.as_str())
        );
        assert!(store.values().iter().all(|(_, v)| v.len() <= 2560));
        assert_eq!(
            read_chunked(&store.reopen(), "acct").unwrap().as_deref(),
            Some(secret.as_str())
        );
    }

    #[test]
    fn failed_chunk_write_keeps_the_previous_secret() {
        let store = windows_store();
        let first = windows_sized_secret();
        write_chunked(&store, "acct", &first).expect("first write");
        let second = first.replace('x', "y");
        FakeStore::matching(&store.fail_set_matching, Some(":b:1"));

        assert!(write_chunked(&store, "acct", &second).is_err());
        assert_eq!(
            read_chunked(&store, "acct").unwrap().as_deref(),
            Some(first.as_str())
        );

        FakeStore::matching(&store.fail_set_matching, None);
        write_chunked(&store, "acct", &second).expect("retry");
        let reopened = store.reopen();
        assert_eq!(
            read_chunked(&reopened, "acct").unwrap().as_deref(),
            Some(second.as_str())
        );
        assert!(
            !store.values().iter().any(|(_, v)| v.contains("xxxx")),
            "previous secret chunks left behind"
        );
    }

    #[test]
    fn oversized_secret_is_rejected_without_touching_the_previous_one() {
        let store = windows_store();
        let first = windows_sized_secret();
        write_chunked(&store, "acct", &first).expect("first write");

        let error = write_chunked(&store, "acct", &"z".repeat(64 * 1024)).expect_err("too large");

        assert_eq!(error, CredentialStoreError::TooLong);
        assert_eq!(
            read_chunked(&store, "acct").unwrap().as_deref(),
            Some(first.as_str())
        );
    }

    #[test]
    fn delete_chunked_removes_every_entry_and_reports_false_success() {
        let store = windows_store();
        write_chunked(&store, "acct", &windows_sized_secret()).expect("write");
        write_chunked(&store, "acct", &windows_sized_secret().replace('x', "y")).expect("rewrite");

        FakeStore::switch(&store.ignore_deletes, true);
        assert!(delete_chunked(&store, "acct").is_err());
        FakeStore::switch(&store.ignore_deletes, false);

        FakeStore::matching(&store.fail_delete_matching, Some(":a:"));
        assert!(delete_chunked(&store, "acct").is_err());
        FakeStore::matching(&store.fail_delete_matching, None);

        delete_chunked(&store, "acct").expect("delete");
        assert!(store.is_empty(), "left: {:?}", store.values());
        assert_eq!(read_chunked(&store, "acct").unwrap(), None);
    }
}
