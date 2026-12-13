#![doc = include_str!("../README.md")]
pub mod policy;
mod session;
mod socket;
pub mod tailnet;
pub use policy::Policy;
pub use session::MAX_FRAME;
pub use session::Session;
pub use socket::listen;
pub use tailnet::Device;
pub use tailnet::Network;
pub use tailnet::discover;
pub use tailnet::verify;
