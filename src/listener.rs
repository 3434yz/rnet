use mio::event::Source;
use mio::net::{TcpListener, UdpSocket, UnixListener};
use mio::{Interest, Registry, Token};
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;

#[cfg(unix)]
use std::path::Path;

use crate::options::{Options, TcpSocketOpt};
use crate::socket::{Socket, apply_tcp_keepalive};
use crate::socket_addr::NetworkAddress;

#[derive(Debug)]
pub struct Listener {
    pub(crate) inner: ListenerInner,
    pub(crate) addr: NetworkAddress,
}

#[derive(Debug)]
pub enum ListenerInner {
    Tcp(TcpListener),
    Udp {
        socket: UdpSocket,
        responder: Arc<std::net::UdpSocket>,
    },
    #[cfg(unix)]
    Unix(UnixListener),
}

impl ListenerInner {
    pub fn local_addr(&self) -> io::Result<NetworkAddress> {
        match self {
            Self::Tcp(l) => l.local_addr().map(NetworkAddress::Tcp),
            Self::Udp { socket, .. } => socket.local_addr().map(NetworkAddress::Udp),
            #[cfg(unix)]
            Self::Unix(l) => l.local_addr().and_then(NetworkAddress::try_from),
        }
    }
}

impl Listener {
    pub fn bind(addr: NetworkAddress, options: Arc<Options>) -> io::Result<Self> {
        let backlog = get_max_listen_backlog();

        match addr {
            NetworkAddress::Tcp(socket_addr) => {
                let listener = create_mio_tcp_listener(socket_addr, &options, backlog)?;
                let local_addr = listener.local_addr()?;
                Ok(Listener {
                    inner: ListenerInner::Tcp(listener),
                    addr: NetworkAddress::Tcp(local_addr),
                })
            }

            NetworkAddress::Udp(socket_addr) => {
                let (socket, responder) = create_mio_udp_listener(socket_addr, &options)?;
                let local_addr = socket.local_addr()?;
                Ok(Listener {
                    inner: ListenerInner::Udp { socket, responder },
                    addr: NetworkAddress::Udp(local_addr),
                })
            }

            #[cfg(unix)]
            NetworkAddress::Unix(path) => {
                let listener = create_mio_unix_listener(&path, &options, backlog)?;
                Ok(Listener {
                    inner: ListenerInner::Unix(listener),
                    addr: NetworkAddress::Unix(path),
                })
            }
        }
    }

    pub fn is_udp(&self) -> bool {
        matches!(self.inner, ListenerInner::Udp { .. })
    }

    pub fn local_addr(&self) -> io::Result<NetworkAddress> {
        Ok(self.addr.clone())
    }

    pub fn network(&self) -> &'static str {
        match &self.addr {
            NetworkAddress::Tcp(addr) => {
                if addr.is_ipv4() {
                    "tcp4"
                } else {
                    "tcp6"
                }
            }
            NetworkAddress::Udp(addr) => {
                if addr.is_ipv4() {
                    "udp4"
                } else {
                    "udp6"
                }
            }
            #[cfg(unix)]
            NetworkAddress::Unix(_) => "unix",
        }
    }

    pub fn accept(&self) -> io::Result<(Socket, NetworkAddress)> {
        match &self.inner {
            ListenerInner::Tcp(l) => {
                let (stream, addr) = l.accept()?;
                Ok((Socket::Tcp(stream), NetworkAddress::Tcp(addr)))
            }
            #[cfg(unix)]
            ListenerInner::Unix(l) => {
                let (stream, addr) = l.accept()?;
                let net_addr = if let Some(path) = addr.as_pathname() {
                    NetworkAddress::Unix(path.to_path_buf())
                } else {
                    NetworkAddress::Unix(std::path::PathBuf::from("unnamed_unix_socket"))
                };
                Ok((Socket::Unix(stream), net_addr))
            }
            ListenerInner::Udp { .. } => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "cannot accept on UDP listener",
            )),
        }
    }

    pub fn recv_from(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        match &self.inner {
            ListenerInner::Udp { socket, .. } => socket.recv_from(buf),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "recv_from is only supported on UDP listeners",
            )),
        }
    }

    pub fn udp_responder(&self, peer: SocketAddr) -> Option<Socket> {
        match &self.inner {
            ListenerInner::Udp { responder, .. } => Some(Socket::UdpResponder {
                socket: responder.clone(),
                peer,
            }),
            _ => None,
        }
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let NetworkAddress::Unix(ref path) = self.addr {
            let _ = std::fs::remove_file(path);
        }
    }
}

impl Source for Listener {
    fn register(
        &mut self,
        registry: &Registry,
        token: Token,
        interests: Interest,
    ) -> io::Result<()> {
        match &mut self.inner {
            ListenerInner::Tcp(l) => registry.register(l, token, interests),
            ListenerInner::Udp { socket, .. } => registry.register(socket, token, interests),
            #[cfg(unix)]
            ListenerInner::Unix(l) => registry.register(l, token, interests),
        }
    }

    fn reregister(
        &mut self,
        registry: &Registry,
        token: Token,
        interests: Interest,
    ) -> io::Result<()> {
        match &mut self.inner {
            ListenerInner::Tcp(l) => registry.reregister(l, token, interests),
            ListenerInner::Udp { socket, .. } => registry.reregister(socket, token, interests),
            #[cfg(unix)]
            ListenerInner::Unix(l) => registry.reregister(l, token, interests),
        }
    }

    fn deregister(&mut self, registry: &Registry) -> io::Result<()> {
        match &mut self.inner {
            ListenerInner::Tcp(l) => registry.deregister(l),
            ListenerInner::Udp { socket, .. } => registry.deregister(socket),
            #[cfg(unix)]
            ListenerInner::Unix(l) => registry.deregister(l),
        }
    }
}

fn create_mio_tcp_listener(
    addr: SocketAddr,
    options: &Options,
    backlog: i32,
) -> io::Result<TcpListener> {
    use socket2::{Domain, Protocol, Socket, Type};

    let domain = if addr.is_ipv4() {
        Domain::IPV4
    } else {
        Domain::IPV6
    };
    let socket = Socket::new(domain, Type::STREAM, Some(Protocol::TCP))?;

    configure_socket(&socket, options)?;

    socket.bind(&addr.into())?;
    socket.listen(backlog)?;

    socket.set_nonblocking(true)?;
    socket.set_tcp_nodelay(matches!(options.tcp_no_delay, TcpSocketOpt::NoDelay))?;

    let sock_ref = socket2::SockRef::from(&socket);
    apply_tcp_keepalive(&sock_ref, options)?;

    let std_listener: std::net::TcpListener = socket.into();
    let mio_listener = TcpListener::from_std(std_listener);

    Ok(mio_listener)
}

fn create_mio_udp_listener(
    addr: SocketAddr,
    options: &Options,
) -> io::Result<(UdpSocket, Arc<std::net::UdpSocket>)> {
    use socket2::{Domain, Protocol, Socket, Type};

    let domain = if addr.is_ipv4() {
        Domain::IPV4
    } else {
        Domain::IPV6
    };
    let socket = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))?;

    configure_socket(&socket, options)?;
    if addr.ip().is_multicast() {
        socket.set_reuse_address(true)?;
    }

    socket.bind(&addr.into())?;

    match addr.ip() {
        IpAddr::V4(v4) if v4.is_multicast() => {
            socket.join_multicast_v4(&v4, &Ipv4Addr::UNSPECIFIED)?;
        }
        IpAddr::V6(v6) if v6.is_multicast() => {
            socket.join_multicast_v6(&v6, options.multicast_interface_index)?;
        }
        _ => {}
    }

    socket.set_nonblocking(true)?;
    let std_udp: std::net::UdpSocket = socket.into();
    let responder = Arc::new(std_udp.try_clone()?);
    let mio_udp = UdpSocket::from_std(std_udp);

    Ok((mio_udp, responder))
}

#[cfg(unix)]
fn create_mio_unix_listener(
    path: &Path,
    options: &Options,
    backlog: i32,
) -> io::Result<UnixListener> {
    use socket2::{Domain, SockAddr, Socket, Type};

    let socket = Socket::new(Domain::UNIX, Type::STREAM, None)?;
    configure_socket(&socket, options)?;

    if path.exists() {
        let _ = std::fs::remove_file(path);
    }

    let addr = SockAddr::unix(path)?;
    socket.bind(&addr)?;
    socket.listen(backlog)?;

    socket.set_nonblocking(true)?;
    let std_listener: std::os::unix::net::UnixListener = socket.into();
    let mio_listener = UnixListener::from_std(std_listener);

    Ok(mio_listener)
}

pub(crate) fn configure_socket(socket: &socket2::Socket, options: &Options) -> io::Result<()> {
    if options.reuse_addr {
        socket.set_reuse_address(true)?;
    }

    #[cfg(all(unix, not(target_os = "solaris"), not(target_os = "illumos")))]
    if options.reuse_port {
        socket.set_reuse_port(true)?;
    }

    if options.socket_recv_buffer > 0 {
        socket.set_recv_buffer_size(options.socket_recv_buffer)?;
    }

    if options.socket_send_buffer > 0 {
        socket.set_send_buffer_size(options.socket_send_buffer)?;
    }

    #[cfg(target_os = "linux")]
    if !options.bind_to_device.is_empty() {
        let device = options.bind_to_device.as_bytes();
        socket.bind_device(Some(device))?;
    }
    Ok(())
}

fn get_max_listen_backlog() -> i32 {
    #[cfg(target_os = "linux")]
    {
        if let Ok(s) = std::fs::read_to_string("/proc/sys/net/core/somaxconn") {
            if let Ok(n) = s.trim().parse::<i32>() {
                return if n > 65535 { 65535 } else { n };
            }
        }
    }
    128
}
