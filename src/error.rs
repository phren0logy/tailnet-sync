//! Typed errors. Internally the crate builds `anyhow` chains; every public
//! function converts them into [`Error`] with an [`ErrorKind`] at its
//! boundary.
use std::fmt;

/// The result type of this crate.
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// What went wrong, in terms an app can act on. More kinds may be added.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ErrorKind {
    /// Tailscale is not installed, not running, logged out, too slow, or
    /// gave a reply this crate cannot use.
    TailscaleUnavailable,
    /// The app's policy has sync turned off.
    SyncOff,
    /// The peer is excluded by the app's policy.
    Excluded,
    /// The policy is not pinned to a tailnet yet.
    NotPinned,
    /// The policy is pinned to a different tailnet than the current one,
    /// for example after an account switch. Never repin automatically.
    TailnetChanged,
    /// The connection comes from an address that is not an eligible peer.
    UnknownPeer,
    /// The peer's identity changed or no longer matches, or the peer
    /// expected a different device.
    PeerChanged,
    /// This device's Tailscale identity or address changed. Rediscover and
    /// rebuild the listener.
    LocalIdentityChanged,
    /// The peer runs a different app or namespace. Do not retry.
    AppMismatch,
    /// The peer speaks a different transport version. One side needs an
    /// update.
    VersionMismatch,
    /// The listening port is already in use on this device.
    AddressInUse,
    /// The listening socket could not be set up.
    Bind,
    /// The listening socket failed after it was set up. Rebuild it.
    Listener,
    /// The connection to the peer could not be made.
    Connect,
    /// The connection closed or failed during a transfer.
    Interrupted,
    /// A frame did not finish within its deadline.
    Timeout,
    /// A frame was oversized or malformed.
    InvalidFrame,
    /// The policy file could not be read or is invalid. It is never reset.
    PolicyRead,
    /// The policy file could not be locked or written.
    PolicyWrite,
    /// An argument was invalid, such as an empty app name.
    InvalidArgument,
}

impl ErrorKind {
    /// Sync is paused by the app's policy or a tailnet change.
    pub fn is_paused(self) -> bool {
        matches!(
            self,
            Self::SyncOff | Self::Excluded | Self::NotPinned | Self::TailnetChanged
        )
    }

    /// Likely to succeed if retried later with backoff.
    pub fn is_transient(self) -> bool {
        matches!(
            self,
            Self::TailscaleUnavailable | Self::Connect | Self::Interrupted | Self::Timeout
        )
    }
}

/// An error from this crate. Its message never includes command output or
/// frame contents.
pub struct Error {
    kind: ErrorKind,
    inner: anyhow::Error,
}

impl Error {
    pub(crate) fn new(kind: ErrorKind, message: impl fmt::Display) -> Self {
        Self {
            kind,
            inner: anyhow::anyhow!("{message}"),
        }
    }

    /// What went wrong.
    pub fn kind(&self) -> ErrorKind {
        self.kind
    }

    /// The listening socket failed and must be rebuilt.
    pub fn is_listener(&self) -> bool {
        matches!(
            self.kind,
            ErrorKind::Listener | ErrorKind::AddressInUse | ErrorKind::Bind
        )
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:#}", self.inner)
    }
}

impl fmt::Debug for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {:#}", self.kind, self.inner)
    }
}

impl std::error::Error for Error {}

/// Give an internal error its public kind. An error that already carries a
/// kind keeps it; `kind` is the default for everything else.
pub(crate) fn public(error: anyhow::Error, kind: ErrorKind) -> Error {
    match error.downcast_ref::<Error>() {
        Some(typed) => Error {
            kind: typed.kind,
            inner: error,
        },
        None => Error { kind, inner: error },
    }
}

/// Tag internal results with a kind.
pub(crate) trait Kind<T> {
    /// Use `kind` unless the error already has one.
    fn or_kind(self, kind: ErrorKind) -> Result<T>;
    /// Always use `kind`.
    fn kind(self, kind: ErrorKind) -> anyhow::Result<T>;
}

impl<T, E: Into<anyhow::Error>> Kind<T> for std::result::Result<T, E> {
    fn or_kind(self, kind: ErrorKind) -> Result<T> {
        self.map_err(|e| public(e.into(), kind))
    }

    fn kind(self, kind: ErrorKind) -> anyhow::Result<T> {
        self.map_err(|e| {
            let e: anyhow::Error = e.into();
            Error { kind, inner: e }.into()
        })
    }
}

/// Fail with a kinded error unless `cond` holds.
macro_rules! require {
    ($cond:expr, $kind:ident, $($msg:tt)+) => {
        if !$cond {
            return Err($crate::error::Error::new(
                $crate::error::ErrorKind::$kind,
                format_args!($($msg)+),
            )
            .into());
        }
    };
}
pub(crate) use require;

#[cfg(test)]
mod tests {
    #[test]
    fn public_types_cross_threads() {
        fn send_sync<T: Send + Sync + 'static>() {}
        send_sync::<super::Error>();
        send_sync::<crate::App>();
        send_sync::<crate::Status>();
        fn send<T: Send>() {}
        send::<crate::Incoming>();
        send::<crate::Session>();
        send::<crate::Listener>();
    }
}
