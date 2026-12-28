// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Whether this process may encrypt a value to store it.
//!
//! A server also runs with an `encryption_key` file that is not the one its
//! stored secrets were encrypted with. What somebody enters then is lost once
//! the right file is back, so it is refused with the reason. `temps_config`
//! finds out ([`EncryptionService::set_saves`]); every value passes here, so no
//! place that saves one can be forgotten.

use std::future::Future;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, PoisonError};

use super::{EncryptionError, EncryptionService};

tokio::task_local! {
    /// Why a value was refused while the task ran, or one it waits for.
    static REFUSED: Arc<Mutex<Option<Refusal>>>;
}

/// What this process may encrypt.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Saves {
    /// Everything: nothing speaks against the key.
    #[default]
    Open,
    /// Everything, and for good: the key is on record as the installation's.
    OnRecord,
    /// Everything: another key is on record, and an administrator started the
    /// server in spite of that.
    InSpiteOfTheRecord,
    /// Only what Temps makes itself: the key opens none of the secrets people
    /// entered.
    OnlyMadeByTemps,
    /// Nothing: while the server ran, another key was put on record.
    Nothing,
}

const ALL: [Saves; 5] = [
    Saves::Open,
    Saves::OnRecord,
    Saves::InSpiteOfTheRecord,
    Saves::OnlyMadeByTemps,
    Saves::Nothing,
];

/// Why a value was not encrypted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    KeyDoesNotFit,
    AnotherKeyIsOnRecord,
}

impl From<Refusal> for EncryptionError {
    fn from(refusal: Refusal) -> Self {
        match refusal {
            Refusal::KeyDoesNotFit => Self::KeyDoesNotFit,
            Refusal::AnotherKeyIsOnRecord => Self::AnotherKeyIsOnRecord,
        }
    }
}

/// Encrypts what Temps makes itself, such as the token of a deployment. That can
/// be made again, so it goes on while [`Saves::OnlyMadeByTemps`].
#[derive(Debug, Clone, Copy)]
pub struct MadeByTemps<'a>(&'a EncryptionService);

impl MadeByTemps<'_> {
    pub fn encrypt(&self, data: &[u8]) -> Result<String, EncryptionError> {
        self.0.encrypt_with_aad(data, &[])
    }

    pub fn encrypt_string(&self, data: &str) -> Result<String, EncryptionError> {
        self.encrypt(data.as_bytes())
    }

    /// [`EncryptionService::encrypt_in`] for such a value.
    pub fn encrypt_in(&self, place: &str, data: &[u8]) -> Result<String, EncryptionError> {
        self.0.seal_in(place, data)
    }

    pub fn encrypt_string_in(&self, place: &str, data: &str) -> Result<String, EncryptionError> {
        self.encrypt_in(place, data.as_bytes())
    }
}

impl EncryptionService {
    /// For a value nobody entered. Whoever uses this says that losing the value
    /// loses nobody's secret.
    pub fn made_by_temps(&self) -> MadeByTemps<'_> {
        MadeByTemps(self)
    }

    pub fn saves(&self) -> Saves {
        let saves = self.saves.load(Ordering::Acquire);
        ALL.into_iter()
            .find(|known| *known as u8 == saves)
            .unwrap_or_default()
    }

    pub fn set_saves(&self, saves: Saves) {
        self.saves.store(saves as u8, Ordering::Release);
    }

    /// An error, and a note for [`with_refusal`], when a value somebody entered
    /// may not be encrypted.
    pub(super) fn refuse_entered(&self) -> Result<(), EncryptionError> {
        match self.saves() {
            Saves::Open | Saves::OnRecord | Saves::InSpiteOfTheRecord => Ok(()),
            Saves::OnlyMadeByTemps => refuse(Refusal::KeyDoesNotFit),
            Saves::Nothing => refuse(Refusal::AnotherKeyIsOnRecord),
        }
    }

    /// The same for any value.
    pub(super) fn refuse_any(&self) -> Result<(), EncryptionError> {
        match self.saves() {
            Saves::Open | Saves::OnRecord | Saves::InSpiteOfTheRecord | Saves::OnlyMadeByTemps => {
                Ok(())
            }
            Saves::Nothing => refuse(Refusal::AnotherKeyIsOnRecord),
        }
    }
}

fn refuse(refusal: Refusal) -> Result<(), EncryptionError> {
    // Outside of `with_refusal` nobody asks.
    let _ = REFUSED.try_with(|refused| {
        *refused.lock().unwrap_or_else(PoisonError::into_inner) = Some(refusal);
    });
    Err(refusal.into())
}

/// Run `work`, and also give why a value was not encrypted meanwhile. Every
/// place that saves one has its own error for that.
pub async fn with_refusal<T>(work: impl Future<Output = T>) -> (T, Option<Refusal>) {
    let refused = Arc::new(Mutex::new(None));
    let answer = REFUSED.scope(refused.clone(), work).await;
    let refusal = *refused.lock().unwrap_or_else(PoisonError::into_inner);
    (answer, refusal)
}

/// `work` for a task of its own that the caller waits for: [`with_refusal`] around
/// the caller also learns what was refused there.
pub fn note_for_caller<F: Future>(work: F) -> impl Future<Output = F::Output> {
    let caller = REFUSED.try_with(Arc::clone).ok();
    async move {
        match caller {
            Some(refused) => REFUSED.scope(refused, work).await,
            None => work.await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::keys::{DataKey, KeyId, KeyPurpose, KeyRing, DATA_KEY_PREFIX};
    use super::*;

    fn service() -> EncryptionService {
        EncryptionService::new(&"a".repeat(64)).unwrap()
    }

    const ENTERED: &str = "s3_sources.secret_key";
    const MADE: &str = "deployment_tokens.encrypted_token";

    /// Entered, made by Temps, and bound to a row, as a workflow's data is.
    fn accepted(service: &EncryptionService) -> [bool; 3] {
        let entered = [
            service.encrypt_string("value"),
            service.encrypt_string_in(ENTERED, "value"),
            service.encrypt_string_for(KeyPurpose::Certificates, "value"),
        ];
        let made = [
            service.made_by_temps().encrypt_string("value"),
            service.made_by_temps().encrypt_string_in(MADE, "value"),
        ];
        let bound = [
            service.encrypt_with_aad(b"value", b"row"),
            service.encrypt_for_with_aad(KeyPurpose::EnvironmentSecrets, b"value", b"row"),
            service.create_project_data_key(1, "key"),
            service.encrypt_with_installation_key(b"value", b""),
        ];
        let all_alike = |answers: &[Result<String, EncryptionError>]| {
            let first = answers[0].is_ok();
            assert!(answers.iter().all(|answer| answer.is_ok() == first));
            first
        };
        [all_alike(&entered), all_alike(&made), all_alike(&bound)]
    }

    /// With every data key open and in use, as a provider outside core opens them
    /// whatever the key file is.
    fn with_data_keys() -> EncryptionService {
        let service = service();
        let mut ring = KeyRing::default();
        for purpose in KeyPurpose::ALL {
            let id = KeyId::generate().unwrap();
            ring.insert(id.clone(), purpose, DataKey::generate().unwrap());
            if purpose != KeyPurpose::Derivation {
                ring.activate(purpose, id);
            }
        }
        ring.require_data_keys();
        service.install_data_keys(ring);
        assert!(service
            .encrypt_string("value")
            .unwrap()
            .starts_with(DATA_KEY_PREFIX));
        service
    }

    #[test]
    fn each_state_says_what_is_encrypted() {
        each_state(&service());
    }

    #[test]
    fn data_keys_encrypt_no_more_than_the_installation_key() {
        let service = with_data_keys();
        each_state(&service);
        service.set_saves(Saves::Nothing);
        let id = service.data_keys().sealing_ids().next().cloned().unwrap();
        assert!(service.encrypt_with_data_key(&id, b"value").is_err());
    }

    fn each_state(service: &EncryptionService) {
        assert_eq!(service.saves(), Saves::Open);
        for (saves, expected) in [
            (Saves::Open, [true; 3]),
            (Saves::OnRecord, [true; 3]),
            (Saves::InSpiteOfTheRecord, [true; 3]),
            (Saves::OnlyMadeByTemps, [false, true, true]),
            (Saves::Nothing, [false; 3]),
        ] {
            service.set_saves(saves);
            assert_eq!(service.saves(), saves);
            assert_eq!(accepted(service), expected, "{saves:?}");
        }
    }

    #[test]
    fn a_value_that_is_there_still_opens() {
        let service = service();
        let sealed = service.encrypt_string("value").unwrap();
        service.set_saves(Saves::Nothing);
        assert_eq!(service.decrypt_string(&sealed).unwrap(), "value");
    }

    #[test]
    fn the_error_says_what_to_do() {
        let service = service();
        service.set_saves(Saves::OnlyMadeByTemps);
        let error = service.encrypt(b"value").unwrap_err().to_string();
        assert!(error.contains("encryption_key file back"), "{error}");
        assert!(error.contains("temps encryption-key keep"), "{error}");
    }

    #[tokio::test]
    async fn a_refusal_is_noted_for_the_work_it_happened_in() {
        let service = service();
        service.set_saves(Saves::OnlyMadeByTemps);
        let (error, refusal) = with_refusal(async { service.encrypt(b"value").is_err() }).await;
        assert!(error);
        assert_eq!(refusal, Some(Refusal::KeyDoesNotFit));
        let (_, refusal) = with_refusal(async { service.made_by_temps().encrypt(b"value") }).await;
        assert_eq!(refusal, None);
    }

    /// Handlers finish a write on a task of its own.
    #[tokio::test]
    async fn a_refusal_on_a_task_the_caller_waits_for_is_noted() {
        let service = Arc::new(service());
        service.set_saves(Saves::OnlyMadeByTemps);
        let refused = |service: &Arc<EncryptionService>| {
            let service = service.clone();
            async move {
                service
                    .encrypt(b"value")
                    .map_err(|_| crate::error_builder::internal_server_error().build())
            }
        };
        let write = crate::detached_write::run_to_completion("save", refused(&service));
        let (answer, refusal) = with_refusal(write).await;
        assert!(answer.is_err());
        assert_eq!(refusal, Some(Refusal::KeyDoesNotFit));
        // Also when nobody asks.
        let write = crate::detached_write::run_to_completion("save", refused(&service));
        assert!(write.await.is_err());
    }
}
