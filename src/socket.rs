use crate::options::{Options, TcpSocketOpt};

use mio::net::{TcpStream, UdpSocket, UnixStream};
use mio::{Interest, Registry, Token, event::Source};

use std::io::{self, Read, Write};
use std::net::SocketAddr;
use std::sync::Arc;

#[derive(Debug)]
pub enum Socket {
    Tcp(TcpStream),
    #[cfg(unix)]
    Unix(UnixStream),
    /// Connected UDP socket (e.g., created via `Client::dial("udp://...")`).
    UdpConnected(UdpSocket),
    /// Connectionless UDP responder tied to a server UDP listener and a peer address.
    UdpResponder {
        socket: Arc<std::net::UdpSocket>,
        peer: SocketAddr,
    },
}

impl Socket {
    pub(crate) fn fd(&self) -> i64 {
        match self {
            Self::Tcp(s) => raw_fd_of(s),
            #[cfg(unix)]
            Self::Unix(s) => raw_fd_of(s),
            Self::UdpConnected(s) => raw_fd_of(s),
            Self::UdpResponder { socket, .. } => raw_fd_of(socket.as_ref()),
        }
    }

    pub fn is_udp(&self) -> bool {
        matches!(self, Self::UdpConnected(_) | Self::UdpResponder { .. })
    }

    pub(crate) fn set_nodelay(&self, nodelay: bool) -> io::Result<()> {
        match self {
            Self::Tcp(s) => s.set_nodelay(nodelay),
            _ => Ok(()),
        }
    }

    pub(crate) fn apply_options(&self, options: &Options) -> io::Result<()> {
        match self {
            Self::Tcp(s) => {
                let nodelay = matches!(options.tcp_no_delay, TcpSocketOpt::NoDelay);
                s.set_nodelay(nodelay)?;
                let sock_ref = socket2::SockRef::from(s);
                apply_tcp_keepalive(&sock_ref, options)?;
                if options.socket_recv_buffer > 0 {
                    sock_ref.set_recv_buffer_size(options.socket_recv_buffer)?;
                }
                if options.socket_send_buffer > 0 {
                    sock_ref.set_send_buffer_size(options.socket_send_buffer)?;
                }
                Ok(())
            }
            Self::UdpConnected(s) => {
                let sock_ref = socket2::SockRef::from(s);
                if options.socket_recv_buffer > 0 {
                    sock_ref.set_recv_buffer_size(options.socket_recv_buffer)?;
                }
                if options.socket_send_buffer > 0 {
                    sock_ref.set_send_buffer_size(options.socket_send_buffer)?;
                }
                Ok(())
            }
            #[cfg(unix)]
            Self::Unix(s) => {
                let sock_ref = socket2::SockRef::from(s);
                if options.socket_recv_buffer > 0 {
                    sock_ref.set_recv_buffer_size(options.socket_recv_buffer)?;
                }
                if options.socket_send_buffer > 0 {
                    sock_ref.set_send_buffer_size(options.socket_send_buffer)?;
                }
                Ok(())
            }
            Self::UdpResponder { .. } => Ok(()),
        }
    }

    pub(crate) fn send_to(&self, buf: &[u8], addr: SocketAddr) -> io::Result<usize> {
        match self {
            Self::UdpResponder { socket, .. } => socket.send_to(buf, addr),
            Self::UdpConnected(s) => s.send_to(buf, addr),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "send_to is only supported on UDP sockets",
            )),
        }
    }
}

pub(crate) fn apply_tcp_keepalive(sock: &socket2::SockRef<'_>, options: &Options) -> io::Result<()> {
    if let Some(keepalive_time) = options.tcp_keepalive {
        sock.set_keepalive(true)?;
        #[cfg(any(
            target_os = "linux",
            target_os = "freebsd",
            target_os = "dragonfly",
            target_os = "macos",
            target_os = "ios",
            target_os = "netbsd",
            target_os = "windows"
        ))]
        {
            let mut ka = socket2::TcpKeepalive::new().with_time(keepalive_time);
            #[cfg(not(target_os = "openbsd"))]
            {
                let interval = options.tcp_keep_interval.unwrap_or(keepalive_time / 5);
                if !interval.is_zero() {
                    ka = ka.with_interval(interval);
                }
            }
            #[cfg(any(
                target_os = "linux",
                target_os = "freebsd",
                target_os = "dragonfly",
                target_os = "macos",
                target_os = "ios",
                target_os = "netbsd"
            ))]
            {
                let retries = options.tcp_keep_count.unwrap_or(5);
                ka = ka.with_retries(retries);
            }
            sock.set_tcp_keepalive(&ka)?;
        }
    }
    Ok(())
}

#[cfg(unix)]
fn raw_fd_of<T: std::os::unix::io::AsRawFd>(s: &T) -> i64 {
    s.as_raw_fd() as i64
}

#[cfg(windows)]
fn raw_fd_of<T: std::os::windows::io::AsRawSocket>(s: &T) -> i64 {
    s.as_raw_socket() as i64
}

impl Source for Socket {
    fn register(
        &mut self,
        registry: &Registry,
        token: Token,
        interests: Interest,
    ) -> io::Result<()> {
        match self {
            Self::Tcp(s) => registry.register(s, token, interests),
            #[cfg(unix)]
            Self::Unix(s) => registry.register(s, token, interests),
            Self::UdpConnected(s) => registry.register(s, token, interests),
            Self::UdpResponder { .. } => Ok(()),
        }
    }

    fn reregister(
        &mut self,
        registry: &Registry,
        token: Token,
        interests: Interest,
    ) -> io::Result<()> {
        match self {
            Self::Tcp(s) => registry.reregister(s, token, interests),
            #[cfg(unix)]
            Self::Unix(s) => registry.reregister(s, token, interests),
            Self::UdpConnected(s) => registry.reregister(s, token, interests),
            Self::UdpResponder { .. } => Ok(()),
        }
    }

    fn deregister(&mut self, registry: &Registry) -> io::Result<()> {
        match self {
            Self::Tcp(s) => registry.deregister(s),
            #[cfg(unix)]
            Self::Unix(s) => registry.deregister(s),
            Self::UdpConnected(s) => registry.deregister(s),
            Self::UdpResponder { .. } => Ok(()),
        }
    }
}

impl Read for Socket {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Tcp(s) => s.read(buf),
            #[cfg(unix)]
            Self::Unix(s) => s.read(buf),
            Self::UdpConnected(s) => s.recv(buf),
            Self::UdpResponder { .. } => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "cannot read directly from UdpResponder",
            )),
        }
    }
}

impl Write for Socket {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Tcp(s) => s.write(buf),
            #[cfg(unix)]
            Self::Unix(s) => s.write(buf),
            Self::UdpConnected(s) => s.send(buf),
            Self::UdpResponder { socket, peer } => socket.send_to(buf, *peer),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Tcp(s) => s.flush(),
            #[cfg(unix)]
            Self::Unix(s) => s.flush(),
            Self::UdpConnected(_) | Self::UdpResponder { .. } => Ok(()),
        }
    }

    fn write_vectored(&mut self, bufs: &[io::IoSlice<'_>]) -> io::Result<usize> {
        match self {
            Self::Tcp(s) => s.write_vectored(bufs),
            #[cfg(unix)]
            Self::Unix(s) => s.write_vectored(bufs),
            Self::UdpConnected(s) => {
                let total: usize = bufs.iter().map(|b| b.len()).sum();
                let mut merged = Vec::with_capacity(total);
                for b in bufs {
                    merged.extend_from_slice(b);
                }
                s.send(&merged)
            }
            Self::UdpResponder { socket, peer } => {
                let total: usize = bufs.iter().map(|b| b.len()).sum();
                let mut merged = Vec::with_capacity(total);
                for b in bufs {
                    merged.extend_from_slice(b);
                }
                socket.send_to(&merged, *peer)
            }
        }
    }
}
