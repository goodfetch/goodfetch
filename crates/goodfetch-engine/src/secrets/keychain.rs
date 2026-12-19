//! The OS keychain as a Secret provider (ADR 0015): `keychain:service/account`
//! is the item of that service and account in this OS's keychain: the
//! login keychain on macOS and the Credential Manager on Windows, through
//! keyring-core's stores, and on Linux the Secret Service of the session's
//! D-Bus (`gnome-keyring`, `KWallet`), spoken directly over zbus
//! ([`secret_service`]), each found through the process's own session.
//! It is a translation point (ADR 0127): keyring-core's errors become a
//! [`ProviderFailure`] in [`translate`], the Secret Service's in
//! [`secret_service::translate`], and nowhere else; a store's own text,
//! which may hold what it was given, is never logged.

#[cfg(target_os = "linux")]
pub(super) mod secret_service;

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use goodfetch_protocol::secret_reference::SecretReference;
use keyring_core::{CredentialStore, Error};
use secrecy::{ExposeSecret as _, SecretString};
use tokio::sync::OnceCell;

use super::{ConfigProblem, PartyText, ProviderFailure, Resolving, SecretProvider};
use crate::tasks::TaskOwner;

/// The OS keychain, or its absence: opened on first use, once per value
/// and its clones, since opening it may connect to a service.
#[derive(Clone)]
pub struct Keychain(Arc<Opening>);

/// A keychain's opening: what opened, once it has, and what opens it.
struct Opening {
    /// What the keychain is, for its debug view.
    kind: &'static str,
    /// What opened: a backend, or none where the keychain does not open.
    opened: OnceCell<Option<Backend>>,
    /// What opens it, called once, on first use.
    open: Opener,
}

/// What opens a keychain: [`open_os`], or a backend chosen for the engine.
type Opener = Box<dyn Fn() -> Pin<Box<dyn Future<Output = Option<Backend>> + Send>> + Send + Sync>;

/// What reaches a keychain's items.
#[derive(Clone)]
enum Backend {
    /// A keyring-core store, whose calls block.
    Store(StoreBackend),
    /// Linux's Secret Service.
    #[cfg(target_os = "linux")]
    SecretService(Arc<secret_service::SecretService>),
}

/// A keyring-core store, plus on macOS whether calls must disable Keychain
/// Services user-interaction dialogs (true for the OS keychain, false for an
/// injected mock store).
#[derive(Clone)]
struct StoreBackend {
    store: Arc<CredentialStore>,
    #[cfg(target_os = "macos")]
    disable_user_interaction: bool,
}

impl StoreBackend {
    fn chosen(store: Arc<CredentialStore>) -> Self {
        Self {
            store,
            #[cfg(target_os = "macos")]
            disable_user_interaction: false,
        }
    }

    #[cfg(not(target_os = "linux"))]
    fn os(store: Arc<CredentialStore>) -> Self {
        Self {
            store,
            #[cfg(target_os = "macos")]
            disable_user_interaction: true,
        }
    }

    fn call<T>(
        &self,
        operation: impl FnOnce(&CredentialStore) -> keyring_core::Result<T>,
    ) -> keyring_core::Result<T> {
        #[cfg(target_os = "macos")]
        if self.disable_user_interaction {
            return without_user_interaction(|| operation(self.store.as_ref()));
        }
        operation(self.store.as_ref())
    }
}

impl std::fmt::Debug for Keychain {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_tuple("Keychain")
            .field(&self.0.kind)
            .finish()
    }
}

impl Keychain {
    /// This OS's keychain, opened on first use.
    pub fn os() -> Self {
        Self::opened_by("os", Box::new(|| Box::pin(open_os())))
    }

    /// No keychain, as on a host without one, found on first use as this
    /// OS's would be.
    pub fn absent() -> Self {
        Self::opened_by("absent", Box::new(|| Box::pin(std::future::ready(None))))
    }

    /// The keychain `store` holds, such as keyring-core's mock store,
    /// opened on first use as this OS's is.
    pub fn of(store: Arc<CredentialStore>) -> Self {
        Self::opened_by(
            "chosen",
            Box::new(move || {
                Box::pin(std::future::ready(Some(Backend::Store(
                    StoreBackend::chosen(Arc::clone(&store)),
                ))))
            }),
        )
    }

    fn opened_by(kind: &'static str, open: Opener) -> Self {
        Self(Arc::new(Opening {
            kind,
            opened: OnceCell::new(),
            open,
        }))
    }

    /// Whether this host has the keychain: whether it opens, which it does
    /// now if no one has.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future leaves the keychain to open on the next call.
    pub async fn available(&self) -> bool {
        self.backend().await.is_some()
    }

    /// Whether this host has the keychain, once it opened or found it does
    /// not, without opening it: none before.
    pub fn answered(&self) -> Option<bool> {
        self.0.opened.get().map(Option::is_some)
    }

    /// Stores `value` as `service`'s `account`, in place of any value it
    /// had, the store's blocking calls running under `owner`.
    ///
    /// # Errors
    ///
    /// The translation of the keychain's failure, `NotConfigured` with no
    /// keychain.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future may leave the value stored or not.
    pub async fn store(
        &self,
        service: &str,
        account: &str,
        value: &SecretString,
        owner: &TaskOwner,
    ) -> Result<(), ProviderFailure> {
        match self.backend().await {
            None => Err(no_keychain()),
            Some(Backend::Store(store)) => {
                let (service, account) = (service.to_owned(), account.to_owned());
                let value = value.clone();
                owner
                    .blocking(move || {
                        store
                            .call(|store| {
                                store
                                    .build(&service, &account, None)
                                    .and_then(|entry| entry.set_password(value.expose_secret()))
                            })
                            .map_err(translate)
                    })
                    .await
            }
            #[cfg(target_os = "linux")]
            Some(Backend::SecretService(service_bus)) => {
                service_bus.store(service, account, value).await
            }
        }
    }

    /// Removes `service`'s `account`, if it is there.
    ///
    /// # Errors
    ///
    /// The translation of the keychain's failure, `NotConfigured` with no
    /// keychain.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future may leave the item there or not.
    pub async fn remove(
        &self,
        service: &str,
        account: &str,
        owner: &TaskOwner,
    ) -> Result<(), ProviderFailure> {
        match self.backend().await {
            None => Err(no_keychain()),
            Some(Backend::Store(store)) => {
                let (service, account) = (service.to_owned(), account.to_owned());
                owner
                    .blocking(move || {
                        match store.call(|store| {
                            store
                                .build(&service, &account, None)
                                .and_then(|entry| entry.delete_credential())
                        }) {
                            Ok(()) | Err(Error::NoEntry) => Ok(()),
                            Err(error) => Err(translate(error)),
                        }
                    })
                    .await
            }
            #[cfg(target_os = "linux")]
            Some(Backend::SecretService(service_bus)) => service_bus.remove(service, account).await,
        }
    }

    /// The value of `service`'s `account`.
    pub(super) async fn read(
        &self,
        service: String,
        account: String,
        owner: &TaskOwner,
    ) -> Result<SecretString, ProviderFailure> {
        match self.backend().await {
            None => Err(no_keychain()),
            Some(Backend::Store(store)) => {
                owner
                    .blocking(move || {
                        store
                            .call(|store| {
                                store
                                    .build(&service, &account, None)
                                    .and_then(|entry| entry.get_password())
                            })
                            .map(SecretString::from)
                            .map_err(translate)
                    })
                    .await
            }
            #[cfg(target_os = "linux")]
            Some(Backend::SecretService(service_bus)) => service_bus.read(&service, &account).await,
        }
    }

    async fn backend(&self) -> Option<Backend> {
        let opening = &*self.0;
        opening
            .opened
            .get_or_init(|| (opening.open)())
            .await
            .clone()
    }
}

/// This OS's keychain, or none where it does not open, such as a Linux
/// host whose session has no Secret Service or a macOS user with no
/// default keychain.
#[cfg(target_os = "linux")]
async fn open_os() -> Option<Backend> {
    let opened = secret_service::SecretService::open().await;
    if opened.is_err() {
        tracing::debug!("no OS keychain on this host; the encrypted local file stands in");
    }
    opened
        .ok()
        .map(|service| Backend::SecretService(Arc::new(service)))
}

/// This OS's keychain, or none where its store does not open. A future, as
/// Linux's, which opens over the bus.
#[cfg(not(target_os = "linux"))]
#[expect(
    clippy::unused_async,
    reason = "Linux's opens over the bus, and both have one signature"
)]
async fn open_os() -> Option<Backend> {
    match os_store() {
        Ok(store) => Some(Backend::Store(StoreBackend::os(store))),
        Err(error) => {
            tracing::debug!(
                failure = kind(&error),
                "no OS keychain on this host; the encrypted local file stands in"
            );
            None
        }
    }
}

/// Serializes macOS Keychain Services calls around process-wide
/// `SecKeychainSetUserInteractionAllowed` toggling so concurrent callers
/// never re-enable modal GUI prompts while another call is in flight.
#[cfg(target_os = "macos")]
static MACOS_USER_INTERACTION: crate::sync::StaticMutex<()> = crate::sync::StaticMutex::new(());

/// Runs `operation` on macOS with Keychain Services user interaction disabled,
/// serialized under [`MACOS_USER_INTERACTION`].
///
/// Fails closed when user interaction cannot be disabled. Leaves user
/// interaction disabled if the process had already turned it off.
#[cfg(target_os = "macos")]
fn without_user_interaction<T>(
    operation: impl FnOnce() -> keyring_core::Result<T>,
) -> keyring_core::Result<T> {
    use security_framework::os::macos::keychain::SecKeychain;

    let _serial = MACOS_USER_INTERACTION.lock();
    let _guard = match SecKeychain::user_interaction_allowed() {
        Ok(false) => None,
        Ok(true) | Err(_) => Some(
            SecKeychain::disable_user_interaction()
                .map_err(apple_native_keyring_store::keychain::decode_error)?,
        ),
    };
    operation()
}

/// The user's login keychain, or none where the user has no default
/// keychain, as a user with no login session or a process whose `HOME`
/// holds no keychain preferences, where every call of the store would
/// fail: the same as a Linux session without a Secret Service.
#[cfg(target_os = "macos")]
fn os_store() -> keyring_core::Result<Arc<CredentialStore>> {
    use security_framework::os::macos::keychain::{SecKeychain, SecPreferencesDomain};
    without_user_interaction(|| -> keyring_core::Result<Arc<CredentialStore>> {
        SecKeychain::default_for_domain(SecPreferencesDomain::User)
            .map_err(apple_native_keyring_store::keychain::decode_error)?;
        Ok(apple_native_keyring_store::keychain::Store::new()?)
    })
}

#[cfg(windows)]
fn os_store() -> keyring_core::Result<Arc<CredentialStore>> {
    Ok(windows_native_keyring_store::Store::new()?)
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn os_store() -> keyring_core::Result<Arc<CredentialStore>> {
    Err(Error::NoDefaultStore)
}

/// The `keychain:` provider over one keychain, whose blocking reads run
/// under `owner`.
pub(super) struct KeychainProvider {
    keychain: Keychain,
    owner: Arc<TaskOwner>,
}

impl KeychainProvider {
    pub(super) fn new(keychain: Keychain, owner: Arc<TaskOwner>) -> Self {
        Self { keychain, owner }
    }
}

impl SecretProvider for KeychainProvider {
    fn resolve<'a>(&'a self, reference: &'a SecretReference) -> Resolving<'a> {
        let (service, account) = reference
            .rest()
            .split_once('/')
            .map(|(service, account)| (service.to_owned(), account.to_owned()))
            .expect("invariant: a `keychain:` reference parses as service/account");
        Box::pin(self.keychain.read(service, account, &self.owner))
    }

    fn check_config(&self) -> Result<(), ConfigProblem> {
        Ok(())
    }
}

/// No keychain on this host.
fn no_keychain() -> ProviderFailure {
    ProviderFailure::NotConfigured(ConfigProblem {
        fix: "This host has no OS keychain (on Linux, no Secret Service such as gnome-keyring on the session's D-Bus); start one, or use a `secretfile:` reference.".to_owned(),
    })
}

/// What a keyring-core error means for a resolution: the translation table
/// (ADR 0127). An error it does not know is logged at `warn` by its kind,
/// never its text.
pub(super) fn translate(error: Error) -> ProviderFailure {
    match error {
        Error::NoEntry => ProviderFailure::Missing,
        Error::NoStorageAccess(_) => ProviderFailure::Refused {
            fix: "The OS keychain refused access: it is locked, or this program may not read the item; unlock it, then try again.".to_owned(),
        },
        #[cfg(target_os = "macos")]
        Error::PlatformFailure(platform) if is_macos_refusal(platform.as_ref()) => {
            ProviderFailure::Refused {
                fix: "The OS keychain refused non-interactive access: it is locked, or this program may not read the item without a prompt; unlock it or allow access, then try again.".to_owned(),
            }
        }
        Error::BadEncoding(_) => ProviderFailure::Refused {
            fix: "The keychain item holds no UTF-8 text; store the value as text.".to_owned(),
        },
        Error::Ambiguous(_) => ProviderFailure::Refused {
            fix: "Several keychain items match this service and account; remove all but one."
                .to_owned(),
        },
        Error::TooLong(..) | Error::Invalid(..) => ProviderFailure::Refused {
            fix: "The OS keychain refuses this service or account name; name the item otherwise."
                .to_owned(),
        },
        other => {
            let failure = kind(&other);
            tracing::warn!(
                provider = "keychain",
                failure,
                "an unrecognized failure of the OS keychain"
            );
            ProviderFailure::Unrecognized(PartyText::new(other.to_string()))
        }
    }
}

/// An error's kind, the only part of it ever logged.
fn kind(error: &Error) -> &'static str {
    match error {
        Error::PlatformFailure(_) => "platform_failure",
        Error::NoStorageAccess(_) => "no_storage_access",
        Error::NoEntry => "no_entry",
        Error::BadEncoding(_) => "bad_encoding",
        Error::BadDataFormat(..) => "bad_data_format",
        Error::BadStoreFormat(_) => "bad_store_format",
        Error::TooLong(..) => "too_long",
        Error::Invalid(..) => "invalid",
        Error::Ambiguous(_) => "ambiguous",
        Error::NoDefaultStore => "no_default_store",
        Error::NotSupportedByStore(_) => "not_supported_by_store",
        _ => "unknown",
    }
}

/// macOS `Security.framework` `OSStatus` codes that mean the keychain refused
/// non-interactive access rather than an unexpected platform fault:
/// `-128` (`errSecUserCanceled`), `-25293` (`errSecAuthFailed`), and
/// `-25308` (`errSecInteractionNotAllowed`).
#[cfg(any(target_os = "macos", test))]
const fn is_macos_refusal_code(code: i32) -> bool {
    const ERR_SEC_USER_CANCELED: i32 = -128;
    const ERR_SEC_AUTH_FAILED: i32 = -25293;
    const ERR_SEC_INTERACTION_NOT_ALLOWED: i32 = -25308;

    matches!(
        code,
        ERR_SEC_USER_CANCELED | ERR_SEC_AUTH_FAILED | ERR_SEC_INTERACTION_NOT_ALLOWED
    )
}

#[cfg(target_os = "macos")]
fn is_macos_refusal(error: &(dyn std::error::Error + Send + Sync + 'static)) -> bool {
    error
        .downcast_ref::<security_framework::base::Error>()
        .is_some_and(|security_error| is_macos_refusal_code(security_error.code()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn macos_refusal_codes_match_interaction_and_auth_denials_only() {
        assert!(is_macos_refusal_code(-25308));
        assert!(is_macos_refusal_code(-25293));
        assert!(is_macos_refusal_code(-128));
        assert!(!is_macos_refusal_code(-25300));
        assert!(!is_macos_refusal_code(-50));
        assert!(!is_macos_refusal_code(0));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_interaction_not_allowed_translates_to_refused() {
        let refused = translate(Error::PlatformFailure(Box::new(
            security_framework::base::Error::from_code(-25308),
        )));
        assert!(matches!(refused, ProviderFailure::Refused { .. }));

        let unrecognized = translate(Error::PlatformFailure(Box::new(
            security_framework::base::Error::from_code(-50),
        )));
        assert!(matches!(unrecognized, ProviderFailure::Unrecognized(_)));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn without_user_interaction_disables_and_restores_keychain_ui() {
        use security_framework::os::macos::keychain::SecKeychain;

        let before = SecKeychain::user_interaction_allowed().unwrap();
        let during =
            without_user_interaction(|| Ok(SecKeychain::user_interaction_allowed().unwrap()))
                .unwrap();
        let after = SecKeychain::user_interaction_allowed().unwrap();

        assert!(!during);
        assert_eq!(after, before);
    }
}
