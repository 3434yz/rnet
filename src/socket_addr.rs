use std::io::{Error, ErrorKind};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::str::FromStr;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Protocol {
    Tcp,
    Udp,
    #[cfg(unix)]
    Unix,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum NetworkAddress {
    Tcp(SocketAddr),
    Udp(SocketAddr),
    #[cfg(unix)]
    Unix(PathBuf),
}

impl NetworkAddress {
    pub fn protocol(&self) -> Protocol {
        match self {
            Self::Tcp(_) => Protocol::Tcp,
            Self::Udp(_) => Protocol::Udp,
            #[cfg(unix)]
            Self::Unix(_) => Protocol::Unix,
        }
    }

    pub fn as_socket_addr(&self) -> Option<SocketAddr> {
        match self {
            Self::Tcp(addr) | Self::Udp(addr) => Some(*addr),
            #[cfg(unix)]
            Self::Unix(_) => None,
        }
    }
}

impl std::fmt::Display for NetworkAddress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Tcp(addr) => write!(f, "tcp://{}", addr),
            Self::Udp(addr) => write!(f, "udp://{}", addr),
            #[cfg(unix)]
            Self::Unix(path) => {
                write!(f, "unix://{}", path.display())
            }
        }
    }
}

fn parse_socket_addr(proto: &str, body: &str, kind: &str) -> Result<SocketAddr, Error> {
    let is_v6_scheme = proto.ends_with('6');
    let is_v4_scheme = proto.ends_with('4');

    let addr_str = if body.starts_with(':') {
        if is_v6_scheme {
            format!("[::]{}", body)
        } else {
            format!("0.0.0.0{}", body)
        }
    } else {
        body.to_string()
    };

    let addr: SocketAddr = addr_str.parse().map_err(|e| {
        Error::new(
            ErrorKind::InvalidInput,
            format!("invalid {} address: {}", kind, e),
        )
    })?;

    if is_v4_scheme && !addr.is_ipv4() {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            format!("{} requires an IPv4 address", proto),
        ));
    }
    if is_v6_scheme && !addr.is_ipv6() {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            format!("{} requires an IPv6 address", proto),
        ));
    }

    Ok(addr)
}

impl FromStr for NetworkAddress {
    type Err = Error;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (proto_str, body) = s
            .split_once("://")
            .ok_or_else(|| Error::new(ErrorKind::InvalidInput, "missing '://' separator"))?;

        if body.is_empty() {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "address body cannot be empty",
            ));
        }

        match proto_str {
            "tcp" | "tcp4" | "tcp6" => {
                let addr = parse_socket_addr(proto_str, body, "tcp")?;
                Ok(NetworkAddress::Tcp(addr))
            }
            "udp" | "udp4" | "udp6" => {
                let addr = parse_socket_addr(proto_str, body, "udp")?;
                Ok(NetworkAddress::Udp(addr))
            }
            #[cfg(unix)]
            "unix" => Ok(NetworkAddress::Unix(PathBuf::from(body))),

            _ => Err(Error::new(
                ErrorKind::InvalidInput,
                format!("unsupported protocol: {}", proto_str),
            )),
        }
    }
}

#[cfg(unix)]
use std::convert::TryFrom;
#[cfg(unix)]
impl TryFrom<std::os::unix::net::SocketAddr> for NetworkAddress {
    type Error = Error;

    fn try_from(sys_addr: std::os::unix::net::SocketAddr) -> Result<Self, Self::Error> {
        if let Some(path) = sys_addr.as_pathname() {
            Ok(NetworkAddress::Unix(path.to_path_buf()))
        } else {
            Err(Error::new(
                ErrorKind::AddrNotAvailable,
                "unix socket is not bound to a filesystem path (abstract or unnamed)",
            ))
        }
    }
}

impl TryFrom<SocketAddr> for NetworkAddress {
    type Error = Error;

    fn try_from(value: SocketAddr) -> Result<Self, Self::Error> {
        Ok(NetworkAddress::Tcp(value))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

    #[test]
    fn test_parse_valid_tcp() {
        let s = "tcp://127.0.0.1:8080";
        let addr: NetworkAddress = s.parse().expect("should parse valid tcp");
        match addr {
            NetworkAddress::Tcp(sa) => {
                assert_eq!(sa.ip(), IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)));
                assert_eq!(sa.port(), 8080);
                assert_eq!(addr.to_string(), "tcp://127.0.0.1:8080");
            }
            _ => panic!("expected Tcp variant"),
        }

        let s = "tcp4://0.0.0.0:9000";
        let addr: NetworkAddress = s.parse().expect("should parse tcp4");
        if let NetworkAddress::Tcp(sa) = addr {
            assert!(sa.ip().is_unspecified());
            assert_eq!(sa.port(), 9000);
        } else {
            panic!("expected Tcp variant for tcp4 scheme");
        }

        let s = "tcp6://[::1]:9000";
        let addr: NetworkAddress = s.parse().expect("should parse tcp6");
        if let NetworkAddress::Tcp(sa) = addr {
            assert_eq!(sa.ip(), IpAddr::V6(Ipv6Addr::LOCALHOST));
            assert_eq!(sa.port(), 9000);
            assert_eq!(addr.to_string(), "tcp://[::1]:9000");
        } else {
            panic!("expected Tcp variant for tcp6 scheme");
        }

        let s = "tcp://:8080";
        let addr: NetworkAddress = s.parse().expect("should parse implicit host");
        if let NetworkAddress::Tcp(sa) = addr {
            assert_eq!(sa.ip(), IpAddr::V4(Ipv4Addr::new(0, 0, 0, 0)));
            assert_eq!(sa.port(), 8080);
            assert_eq!(addr.to_string(), "tcp://0.0.0.0:8080");
        } else {
            panic!("expected Tcp variant");
        }

        let s = "tcp6://:8080";
        let addr: NetworkAddress = s.parse().expect("should parse implicit ipv6 host");
        if let NetworkAddress::Tcp(sa) = addr {
            assert_eq!(sa.ip(), IpAddr::V6(Ipv6Addr::UNSPECIFIED));
            assert_eq!(sa.port(), 8080);
        } else {
            panic!("expected Tcp variant");
        }
    }

    #[test]
    fn test_parse_valid_udp() {
        let s = "udp://127.0.0.1:9991";
        let addr: NetworkAddress = s.parse().expect("should parse udp");
        match addr {
            NetworkAddress::Udp(sa) => {
                assert_eq!(sa.ip(), IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)));
                assert_eq!(sa.port(), 9991);
                assert_eq!(addr.to_string(), "udp://127.0.0.1:9991");
                assert_eq!(addr.protocol(), Protocol::Udp);
            }
            _ => panic!("expected Udp variant"),
        }

        let s = "udp6://[::1]:9992";
        let addr: NetworkAddress = s.parse().expect("should parse udp6");
        match addr {
            NetworkAddress::Udp(sa) => {
                assert_eq!(sa.ip(), IpAddr::V6(Ipv6Addr::LOCALHOST));
                assert_eq!(sa.port(), 9992);
            }
            _ => panic!("expected Udp variant"),
        }

        let s = "udp://:9993";
        let addr: NetworkAddress = s.parse().expect("should parse implicit udp host");
        match addr {
            NetworkAddress::Udp(sa) => {
                assert_eq!(sa.ip(), IpAddr::V4(Ipv4Addr::UNSPECIFIED));
                assert_eq!(sa.port(), 9993);
            }
            _ => panic!("expected Udp variant"),
        }
    }

    #[test]
    #[cfg(unix)]
    fn test_parse_valid_unix() {
        let s = "unix:///tmp/rnet.sock";
        let addr: NetworkAddress = s.parse().expect("should parse unix");
        match addr {
            NetworkAddress::Unix(ref path) => {
                assert_eq!(path.to_str().unwrap(), "/tmp/rnet.sock");
                assert_eq!(addr.to_string(), "unix:///tmp/rnet.sock");
            }
            _ => panic!("expected Unix variant"),
        }
    }

    #[test]
    fn test_parse_bad() {
        let err = "tulip://howdy".parse::<NetworkAddress>();
        assert!(err.is_err());
        assert_eq!(err.unwrap_err().kind(), std::io::ErrorKind::InvalidInput);

        let err = "howdy".parse::<NetworkAddress>();
        assert!(err.is_err());
        assert_eq!(err.unwrap_err().to_string(), "missing '://' separator");

        let err = "tcp://".parse::<NetworkAddress>();
        assert!(err.is_err());
        assert_eq!(err.unwrap_err().to_string(), "address body cannot be empty");

        let err = "unix://".parse::<NetworkAddress>();
        assert!(err.is_err());

        let err = ":foo".parse::<NetworkAddress>();
        assert!(err.is_err());

        // Mismatched IP family
        assert!("tcp4://[::1]:8080".parse::<NetworkAddress>().is_err());
        assert!("tcp6://127.0.0.1:8080".parse::<NetworkAddress>().is_err());
        assert!("udp4://[::1]:8080".parse::<NetworkAddress>().is_err());
        assert!("udp6://127.0.0.1:8080".parse::<NetworkAddress>().is_err());
    }

    #[test]
    fn test_edge_cases() {
        let err = "TCP://127.0.0.1:80".parse::<NetworkAddress>();
        assert!(err.is_err());

        let err = "tcp://127.0.0.1:8080/foo".parse::<NetworkAddress>();
        assert!(err.is_err());
        assert!(err.unwrap_err().to_string().contains("invalid tcp address"));
    }
}
