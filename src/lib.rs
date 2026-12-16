#![doc = include_str!("../README.md")]
mod app;
pub mod embedded;
mod error;
mod policy;
mod session;

mod status;
mod tailnet;
pub use app::App;
pub use app::Incoming;
pub use embedded::{Node, NodeListener as Listener, NodeState};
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
