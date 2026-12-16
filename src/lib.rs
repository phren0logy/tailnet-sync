#![doc = include_str!("../README.md")]
mod app;
#[cfg(feature = "embedded")]
pub mod embedded;
mod error;
mod policy;
mod session;
mod socket;
mod status;
mod tailnet;
pub use app::App;
pub use app::Incoming;
pub use app::Listener;
pub use error::Error;
pub use error::ErrorKind;
pub use error::Result;
pub use policy::Policy;
pub use session::MAX_FRAME;
pub use session::Session;
pub use session::SessionTimings;
pub use status::PeerStatus;
pub use status::State;
pub use status::Status;
pub use tailnet::Device;
pub use tailnet::Network;
pub use tailnet::discover;
pub use tailnet::verify;
