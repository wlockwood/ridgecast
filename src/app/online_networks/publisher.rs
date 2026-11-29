use crate::app::credential_store::{Store, StoreError};
use zeroize::Zeroizing;

use super::{OnlineClient, OnlineError};

#[derive(Clone)]
pub(super) struct PublisherCredential {
    pub(super) client: OnlineClient,
    typed_token: Option<Zeroizing<String>>,
    session_only: bool,
}

#[derive(Clone)]
pub(super) struct PublisherSession {
    pub(super) client: OnlineClient,
    pub(super) notice: Option<&'static str>,
    session_only: bool,
}

impl PublisherCredential {
    // Resolve on a worker because the credential store can require user interaction.
    pub(super) fn resolve(
        host: &str,
        token: Zeroizing<String>,
        session: Option<PublisherSession>,
    ) -> Result<Self, OnlineError> {
        let origin = OnlineClient::publisher_origin(host)?;
        if !token.is_empty() {
            return Ok(Self {
                client: OnlineClient::for_publisher(&origin, &token)?,
                typed_token: Some(token),
                session_only: false,
            });
        }
        let session = session.filter(|session| session.client.origin() == origin);
        if !session.as_ref().is_some_and(|session| session.session_only) {
            // Another RidgeCast instance may have replaced this host's saved token.
            match saved_client(&origin) {
                Ok(Some(client)) => {
                    return Ok(Self {
                        client,
                        typed_token: None,
                        session_only: false,
                    });
                }
                Err(error) if session.is_none() => return Err(error),
                _ => {}
            }
        }
        let session = session.ok_or(OnlineError::PublisherCredential(
            "No publisher token is saved for this host. Paste its token and try again.",
        ))?;
        Ok(Self {
            client: session.client,
            typed_token: None,
            session_only: session.session_only,
        })
    }

    // Call only after the host has confirmed that this credential can publish.
    pub(super) fn remember_verified(self) -> PublisherSession {
        let mut session_only = self.session_only;
        let notice = self.typed_token.map(|token| {
            match Store::Publisher.save(self.client.origin(), &token) {
                Ok(()) => "Publisher token saved on this computer.",
                Err(error) => {
                    session_only = true;
                    store_message(error)
                }
            }
        });
        PublisherSession {
            client: self.client,
            notice,
            session_only,
        }
    }
}

pub(super) fn saved_client(host: &str) -> Result<Option<OnlineClient>, OnlineError> {
    let origin = OnlineClient::publisher_origin(host)?;
    match Store::Publisher.load(&origin) {
        Ok(token) => OnlineClient::for_publisher(&origin, &token)
            .map(Some)
            .map_err(|error| match error {
                OnlineError::InvalidInput => OnlineError::PublisherCredential(
                    "The saved publisher token is invalid. Paste the current token to replace it.",
                ),
                error => error,
            }),
        #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
        Err(StoreError::Missing) => Ok(None),
        Err(error) => Err(OnlineError::PublisherCredential(store_message(error))),
    }
}

fn store_message(error: StoreError) -> &'static str {
    match error {
        #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
        StoreError::Missing | StoreError::Read => {
            "RidgeCast could not read the saved publisher token. Check your system credential store or paste the token again."
        }
        #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
        StoreError::Write => {
            "Connected for this session. RidgeCast could not save the publisher token. Check your system credential store and enter the token again to retry saving it."
        }
        #[cfg(target_os = "linux")]
        StoreError::MissingHelper => {
            "Install secret-tool and unlock your desktop keyring to save or reuse publisher tokens. You can paste a token to use it for this session."
        }
        #[cfg(not(any(windows, target_os = "linux")))]
        StoreError::Unsupported => {
            "This platform cannot save RidgeCast publisher tokens. Paste a token to use it for this session."
        }
    }
}
