//! Sockets pinned to this device's Tailscale address and, on Linux and
//! macOS, to the network interface that owns it.
//!
//! Both systems accept a packet for a local address on any interface ("weak
//! host" model), and a LAN or another VPN can use addresses that overlap
//! 100.64.0.0/10. Tailscale's own routes and firewall rules normally keep
//! that traffic apart, but they can be changed or disabled. Binding the
//! socket to the interface keeps that guarantee inside the crate: Linux uses
//! `SO_BINDTODEVICE`, macOS `IP_BOUND_IF`. Windows binds only the address.
use std::net::IpAddr;
use std::net::SocketAddr;
use std::net::TcpListener;
use std::net::TcpStream;
use std::time::Duration;

use anyhow::Context;
use anyhow::Result;
use socket2::Domain;
use socket2::Protocol;
use socket2::Socket;
use socket2::Type;

use crate::Device;
use crate::Network;
use crate::error::ErrorKind;
use crate::error::Kind;

/// Listen for sessions on this device's Tailscale address only.
///
/// On Linux and macOS the listener is also bound to the interface that owns
/// that address (`tailscale0` or a `utun` device), so traffic arriving on a
/// LAN or another VPN never reaches it. Linux still delivers same-machine connections;
/// session verification rejects those. `SO_REUSEADDR` (Unix only) lets a
/// restarted app rebind while old connections are in `TIME_WAIT`; on Linux it
/// never lets a second listener share a live port. Windows is skipped
/// because there the option would let another program share the port.
/// Fails if no interface owns the address, for example in Tailscale's
/// userspace-networking mode.
pub(crate) fn listen(net: &Network, port: u16) -> Result<TcpListener> {
    let socket = pinned(net.me.ip).kind(ErrorKind::Bind)?;
    #[cfg(unix)]
    socket.set_reuse_address(true).kind(ErrorKind::Bind)?;
    if let Err(error) = socket.bind(&SocketAddr::new(net.me.ip, port).into()) {
        let kind = if error.kind() == std::io::ErrorKind::AddrInUse {
            ErrorKind::AddressInUse
        } else {
            ErrorKind::Bind
        };
        return Err(error)
            .with_context(|| format!("bind {}:{port}", net.me.ip))
            .kind(kind);
    }
    socket.listen(16).kind(ErrorKind::Bind)?;
    Ok(socket.into())
}

/// Connect from this device's Tailscale address (and interface, on Linux and
/// macOS).
pub(crate) fn dial(
    net: &Network,
    peer: &Device,
    port: u16,
    timeout: Duration,
) -> Result<TcpStream> {
    let connect = || -> Result<TcpStream> {
        let socket = pinned(net.me.ip)?;
        socket.bind(&SocketAddr::new(net.me.ip, 0).into())?;
        socket
            .connect_timeout(&SocketAddr::new(peer.ip, port).into(), timeout)
            .with_context(|| format!("connect {}:{port}", peer.ip))?;
        Ok(socket.into())
    };
    connect().kind(ErrorKind::Connect)
}

fn pinned(ip: IpAddr) -> Result<Socket> {
    let socket = Socket::new(
        Domain::for_address(SocketAddr::new(ip, 0)),
        Type::STREAM,
        Some(Protocol::TCP),
    )?;
    #[cfg(target_os = "linux")]
    {
        let name = interface(ip)?;
        socket
            .bind_device(Some(name.as_bytes()))
            .with_context(|| format!("bind to interface {name}"))?;
    }
    #[cfg(target_os = "macos")]
    {
        let name = interface(ip)?;
        let index = index(&name)?;
        socket
            .bind_device_by_index_v4(Some(index))
            .with_context(|| format!("bind to interface {name}"))?;
    }
    Ok(socket)
}

/// The kernel's index for the interface `name`.
#[cfg(target_os = "macos")]
pub(crate) fn index(name: &str) -> Result<std::num::NonZeroU32> {
    let c = std::ffi::CString::new(name)?;
    // SAFETY: c is a valid NUL-terminated string for the duration of the call.
    let index = unsafe { libc::if_nametoindex(c.as_ptr()) };
    std::num::NonZeroU32::new(index).with_context(|| format!("no interface named {name}"))
}

/// The one interface that carries `ip`. Ambiguity is an error.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn interface(ip: IpAddr) -> Result<String> {
    use std::ffi::CStr;
    use std::net::Ipv4Addr;
    use std::net::Ipv6Addr;

    let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs writes a list head that we free exactly once below.
    if unsafe { libc::getifaddrs(&mut list) } != 0 {
        return Err(std::io::Error::last_os_error()).context("list network interfaces");
    }
    let mut names = Vec::new();
    let mut cursor = list;
    while !cursor.is_null() {
        // SAFETY: cursor is a node of the list returned by getifaddrs, which
        // stays valid until freeifaddrs. Address pointers may be null, and
        // their family says which sockaddr type they point to.
        unsafe {
            let entry = &*cursor;
            let addr = entry.ifa_addr;
            let found = if addr.is_null() {
                None
            } else {
                match i32::from((*addr).sa_family) {
                    libc::AF_INET => {
                        let v4 = &*(addr as *const libc::sockaddr_in);
                        Some(IpAddr::V4(Ipv4Addr::from(u32::from_be(v4.sin_addr.s_addr))))
                    }
                    libc::AF_INET6 => {
                        let v6 = &*(addr as *const libc::sockaddr_in6);
                        Some(IpAddr::V6(Ipv6Addr::from(v6.sin6_addr.s6_addr)))
                    }
                    _ => None,
                }
            };
            if found == Some(ip) && !entry.ifa_name.is_null() {
                names.push(
                    CStr::from_ptr(entry.ifa_name)
                        .to_string_lossy()
                        .into_owned(),
                );
            }
            cursor = entry.ifa_next;
        }
    }
    // SAFETY: list came from a successful getifaddrs call.
    unsafe { libc::freeifaddrs(list) };
    names.sort();
    names.dedup();
    match names.as_slice() {
        [name] => Ok(name.clone()),
        [] => anyhow::bail!("no local interface owns {ip}; is Tailscale using a TUN device?"),
        _ => anyhow::bail!("{ip} is on several interfaces: {names:?}"),
    }
}
