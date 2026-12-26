//! Loopback DNS-over-TCP relay for the privileged desktop helper.
//!
//! The proxy core's DNS module is pointed at this relay while tunnel mode is
//! active. Its upstream sockets are bound to the physical interface so a full
//! TUN (whose default route carries every unbound socket) cannot capture the
//! core's own DNS queries and loop them back through tun2socks. Loopback
//! upstreams stay unbound because loopback never enters the TUN.

use std::io::{self, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use socket2::{Domain, Protocol, Socket, Type};

const UPSTREAM_TIMEOUT: Duration = Duration::from_secs(3);
const CLIENT_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Default)]
pub struct RelayBinding {
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub dev4: Option<String>,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub dev6: Option<String>,
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    pub index4: Option<u32>,
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    pub index6: Option<u32>,
}

pub struct DnsRelay {
    #[cfg_attr(not(test), allow(dead_code))]
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl DnsRelay {
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }
}

impl Drop for DnsRelay {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

pub fn parse_upstreams(values: &[String], relay_port: u16) -> Vec<SocketAddr> {
    let mut out = Vec::new();
    for raw in values {
        let raw = raw.trim();
        if raw.is_empty() {
            continue;
        }
        let parsed = raw
            .parse::<IpAddr>()
            .map(|ip| SocketAddr::new(ip, 53))
            .or_else(|_| raw.parse::<SocketAddr>());
        let Ok(addr) = parsed else {
            continue;
        };
        if addr.port() == relay_port && addr.ip().is_loopback() && relay_port != 0 {
            continue;
        }
        if !out.contains(&addr) {
            out.push(addr);
        }
    }
    out
}

pub fn start(
    port: u16,
    upstream_values: &[String],
    binding: RelayBinding,
) -> Result<DnsRelay, String> {
    let listener = TcpListener::bind(("127.0.0.1", port))
        .map_err(|error| format!("bind DNS relay 127.0.0.1:{port}: {error}"))?;
    let addr = listener
        .local_addr()
        .map_err(|error| format!("DNS relay address: {error}"))?;
    let mut upstreams = parse_upstreams(upstream_values, addr.port());
    // Filter to upstreams this host can actually route outside the tunnel, plus
    // loopback resolvers (which never enter the TUN).
    upstreams.retain(|upstream| upstream.ip().is_loopback() || binding.available(upstream));
    if upstreams.is_empty() {
        return Err(format!(
            "DNS relay has no usable upstream server (got {})",
            upstream_values.join(", ")
        ));
    }
    listener
        .set_nonblocking(true)
        .map_err(|error| format!("DNS relay nonblocking: {error}"))?;
    let stop = Arc::new(AtomicBool::new(false));
    let thread_stop = stop.clone();
    let thread = thread::Builder::new()
        .name("bamdad-dns-relay".to_string())
        .spawn(move || {
            while !thread_stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((client, _)) => {
                        let upstreams = upstreams.clone();
                        let binding = binding.clone();
                        let _ = thread::Builder::new()
                            .name("bamdad-dns-client".to_string())
                            .spawn(move || serve_client(client, &upstreams, &binding));
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(20));
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        })
        .map_err(|error| format!("start DNS relay: {error}"))?;
    Ok(DnsRelay {
        addr,
        stop,
        thread: Some(thread),
    })
}

impl RelayBinding {
    fn available(&self, upstream: &SocketAddr) -> bool {
        if upstream.is_ipv4() {
            self.family_binding(true).is_some()
        } else {
            self.family_binding(false).is_some()
        }
    }

    #[cfg(target_os = "linux")]
    fn family_binding(&self, ipv4: bool) -> Option<u32> {
        if ipv4 {
            self.dev4.as_ref().filter(|dev| !dev.is_empty()).map(|_| 0)
        } else {
            self.dev6.as_ref().filter(|dev| !dev.is_empty()).map(|_| 0)
        }
    }

    #[cfg(any(target_os = "macos", windows))]
    fn family_binding(&self, ipv4: bool) -> Option<u32> {
        if ipv4 {
            self.index4.filter(|index| *index != 0)
        } else {
            self.index6.filter(|index| *index != 0)
        }
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    fn family_binding(&self, _ipv4: bool) -> Option<u32> {
        None
    }
}

fn serve_client(mut client: TcpStream, upstreams: &[SocketAddr], binding: &RelayBinding) {
    let _ = client.set_read_timeout(Some(CLIENT_IDLE_TIMEOUT));
    let _ = client.set_write_timeout(Some(UPSTREAM_TIMEOUT));
    loop {
        let Some(query) = read_dns_message(&mut client) else {
            return;
        };
        let Some(response) = forward_query(&query, upstreams, binding) else {
            return;
        };
        let Ok(length) = u16::try_from(response.len()) else {
            return;
        };
        let mut framed = Vec::with_capacity(2 + response.len());
        framed.extend_from_slice(&length.to_be_bytes());
        framed.extend_from_slice(&response);
        if client.write_all(&framed).is_err() {
            return;
        }
    }
}

fn read_dns_message(stream: &mut TcpStream) -> Option<Vec<u8>> {
    let mut length = [0u8; 2];
    stream.read_exact(&mut length).ok()?;
    let length = usize::from(u16::from_be_bytes(length));
    if length == 0 {
        return None;
    }
    let mut message = vec![0u8; length];
    stream.read_exact(&mut message).ok()?;
    Some(message)
}

fn forward_query(
    query: &[u8],
    upstreams: &[SocketAddr],
    binding: &RelayBinding,
) -> Option<Vec<u8>> {
    let Ok(length) = u16::try_from(query.len()) else {
        return None;
    };
    for upstream in upstreams {
        let Ok(mut conn) = connect_upstream(*upstream, binding) else {
            continue;
        };
        let _ = conn.set_read_timeout(Some(UPSTREAM_TIMEOUT));
        let _ = conn.set_write_timeout(Some(UPSTREAM_TIMEOUT));
        let mut framed = Vec::with_capacity(2 + query.len());
        framed.extend_from_slice(&length.to_be_bytes());
        framed.extend_from_slice(query);
        if conn.write_all(&framed).is_err() {
            continue;
        }
        let Some(response) = read_dns_message(&mut conn) else {
            continue;
        };
        return Some(response);
    }
    None
}

fn connect_upstream(addr: SocketAddr, binding: &RelayBinding) -> io::Result<TcpStream> {
    if addr.ip().is_loopback() {
        let stream = TcpStream::connect_timeout(&addr, UPSTREAM_TIMEOUT)?;
        let _ = stream.set_nodelay(true);
        return Ok(stream);
    }
    let domain = if addr.is_ipv4() {
        Domain::IPV4
    } else {
        Domain::IPV6
    };
    let socket = Socket::new(domain, Type::STREAM, Some(Protocol::TCP))?;
    bind_physical(&socket, addr, binding)?;
    socket.connect_timeout(&addr.into(), UPSTREAM_TIMEOUT)?;
    let stream: TcpStream = socket.into();
    let _ = stream.set_nodelay(true);
    Ok(stream)
}

#[cfg(target_os = "linux")]
fn bind_physical(socket: &Socket, addr: SocketAddr, binding: &RelayBinding) -> io::Result<()> {
    let dev = if addr.is_ipv4() {
        binding.dev4.as_deref()
    } else {
        binding.dev6.as_deref()
    }
    .filter(|dev| !dev.is_empty())
    .ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "no physical interface for DNS upstream",
        )
    })?;
    socket.bind_device(Some(dev.as_bytes()))
}

#[cfg(target_os = "macos")]
fn bind_physical(socket: &Socket, addr: SocketAddr, binding: &RelayBinding) -> io::Result<()> {
    use std::num::NonZeroU32;
    if addr.is_ipv4() {
        let index = binding.index4.and_then(NonZeroU32::new).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "no physical IPv4 interface for DNS",
            )
        })?;
        socket.bind_device_by_index_v4(Some(index))
    } else {
        let index = binding.index6.and_then(NonZeroU32::new).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "no physical IPv6 interface for DNS",
            )
        })?;
        socket.bind_device_by_index_v6(Some(index))
    }
}

#[cfg(windows)]
fn bind_physical(socket: &Socket, addr: SocketAddr, binding: &RelayBinding) -> io::Result<()> {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{
        setsockopt, IPPROTO_IP, IPPROTO_IPV6, IPV6_UNICAST_IF, IP_UNICAST_IF, SOCKET,
    };
    let raw = socket.as_raw_socket() as SOCKET;
    let value = if addr.is_ipv4() {
        let index = binding.index4.filter(|index| *index != 0).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "no physical IPv4 interface for DNS",
            )
        })?;
        // Windows expects IP_UNICAST_IF as the interface index in network order.
        let bytes = index.to_be_bytes();
        let result = unsafe { setsockopt(raw, IPPROTO_IP, IP_UNICAST_IF, bytes.as_ptr(), 4) };
        return if result == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        };
    } else {
        binding.index6.filter(|index| *index != 0).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "no physical IPv6 interface for DNS",
            )
        })?
    };
    let bytes = value.to_ne_bytes();
    let result = unsafe { setsockopt(raw, IPPROTO_IPV6, IPV6_UNICAST_IF, bytes.as_ptr(), 4) };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn bind_physical(_socket: &Socket, _addr: SocketAddr, _binding: &RelayBinding) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "physical DNS relay binding is unsupported on this platform",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_upstreams_and_filters_invalid_or_self() {
        let list = vec![
            "1.1.1.1".to_string(),
            " 8.8.8.8 ".to_string(),
            "::1".to_string(),
            "not-an-ip".to_string(),
            "127.0.0.1:15353".to_string(),
        ];
        let parsed = parse_upstreams(&list, 15353);
        assert_eq!(
            parsed,
            vec![
                "1.1.1.1:53".parse::<SocketAddr>().unwrap(),
                "8.8.8.8:53".parse::<SocketAddr>().unwrap(),
                "[::1]:53".parse::<SocketAddr>().unwrap()
            ]
        );
    }

    #[test]
    fn relay_forwards_tcp_dns_framing() {
        let upstream = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let upstream_port = upstream.local_addr().unwrap().port();
        thread::spawn(move || {
            let (mut conn, _) = upstream.accept().unwrap();
            let query = read_dns_message(&mut conn).unwrap();
            let mut response = query.clone();
            response[0] ^= 0xff;
            let len = (response.len() as u16).to_be_bytes();
            conn.write_all(&len).unwrap();
            conn.write_all(&response).unwrap();
        });
        let relay = start(
            0,
            &[format!("127.0.0.1:{upstream_port}")],
            RelayBinding::default(),
        )
        .unwrap();
        let mut client = TcpStream::connect(relay.addr()).unwrap();
        let query = vec![1u8, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];
        client
            .write_all(&(query.len() as u16).to_be_bytes())
            .unwrap();
        client.write_all(&query).unwrap();
        let response = read_dns_message(&mut client).unwrap();
        assert_eq!(response.len(), query.len());
        assert_eq!(response[0], query[0] ^ 0xff);
        assert_eq!(&response[1..], &query[1..]);
    }
}
