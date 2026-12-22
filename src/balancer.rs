use crate::event_loop::EventLoopHandle;
use crate::options::LoadBalancing;
use crate::socket_addr::NetworkAddress;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

pub trait LoadBalancer: Send + Sync {
    fn select(&self, workers: &[Arc<EventLoopHandle>], peer_addr: &NetworkAddress) -> usize;
}

pub struct Balancer {
    inner: Box<dyn LoadBalancer>,
}

impl Balancer {
    pub fn new(option: LoadBalancing) -> Self {
        let inner: Box<dyn LoadBalancer> = match option {
            LoadBalancing::RoundRobin => Box::new(RoundRobin::default()),
            LoadBalancing::LeastConnections => Box::new(LeastConnections::default()),
            LoadBalancing::SourceAddrHash => Box::new(SourceAddrHash::default()),
        };
        Self { inner }
    }

    pub fn custom<B: LoadBalancer + 'static>(lb: B) -> Self {
        Self {
            inner: Box::new(lb),
        }
    }

    pub fn select(&self, workers: &[Arc<EventLoopHandle>], peer_addr: &NetworkAddress) -> usize {
        self.inner.select(workers, peer_addr)
    }
}

pub struct RoundRobin {
    next: AtomicUsize,
}

impl RoundRobin {
    pub fn new() -> Self {
        Self {
            next: AtomicUsize::new(0),
        }
    }
}

impl Default for RoundRobin {
    fn default() -> Self {
        Self::new()
    }
}

impl LoadBalancer for RoundRobin {
    fn select(&self, workers: &[Arc<EventLoopHandle>], _peer_addr: &NetworkAddress) -> usize {
        if workers.is_empty() {
            return 0;
        }
        let current = self.next.fetch_add(1, Ordering::Relaxed);
        current % workers.len()
    }
}

#[derive(Default)]
pub struct LeastConnections;

impl LoadBalancer for LeastConnections {
    fn select(&self, workers: &[Arc<EventLoopHandle>], _peer_addr: &NetworkAddress) -> usize {
        if workers.is_empty() {
            return 0;
        }
        workers
            .iter()
            .enumerate()
            .min_by_key(|(_, handle)| handle.connection_count())
            .map(|(idx, _)| idx)
            .unwrap_or(0)
    }
}

#[derive(Default)]
pub struct SourceAddrHash;

impl LoadBalancer for SourceAddrHash {
    fn select(&self, workers: &[Arc<EventLoopHandle>], peer_addr: &NetworkAddress) -> usize {
        if workers.is_empty() {
            return 0;
        }
        let hash = fnv1a_addr(peer_addr);
        (hash as usize) % workers.len()
    }
}

#[inline]
fn fnv1a_bytes(bytes: &[u8]) -> u64 {
    const FNV_OFFSET: u64 = 0xcbf29ce484222325;
    const FNV_PRIME: u64 = 0x100000001b3;
    let mut hash = FNV_OFFSET;
    for &b in bytes {
        hash ^= b as u64;
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

fn fnv1a_addr(addr: &NetworkAddress) -> u64 {
    match addr {
        NetworkAddress::Tcp(sa) | NetworkAddress::Udp(sa) => {
            let mut buf = [0u8; 18];
            let len = match sa.ip() {
                std::net::IpAddr::V4(v4) => {
                    buf[..4].copy_from_slice(&v4.octets());
                    buf[4..6].copy_from_slice(&sa.port().to_be_bytes());
                    6
                }
                std::net::IpAddr::V6(v6) => {
                    buf[..16].copy_from_slice(&v6.octets());
                    buf[16..18].copy_from_slice(&sa.port().to_be_bytes());
                    18
                }
            };
            fnv1a_bytes(&buf[..len])
        }
        #[cfg(unix)]
        NetworkAddress::Unix(path) => fnv1a_bytes(path.to_string_lossy().as_bytes()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::poller::{Poller, Waker};

    fn make_workers(n: usize) -> Vec<Arc<EventLoopHandle>> {
        (0..n)
            .map(|idx| {
                let poll = Poller::new().unwrap();
                let waker = Arc::new(Waker::new(poll.registry()).unwrap());
                let (u_tx, _u_rx) = crossbeam::channel::unbounded();
                let (c_tx, _c_rx) = crossbeam::channel::unbounded();
                Arc::new(EventLoopHandle::new(
                    idx,
                    u_tx,
                    c_tx,
                    waker,
                    Arc::new(AtomicUsize::new(0)),
                ))
            })
            .collect()
    }

    #[test]
    fn test_round_robin() {
        let workers = make_workers(3);
        let addr: NetworkAddress = "tcp://127.0.0.1:10000".parse().unwrap();
        let lb = Balancer::new(LoadBalancing::RoundRobin);
        assert_eq!(lb.select(&workers, &addr), 0);
        assert_eq!(lb.select(&workers, &addr), 1);
        assert_eq!(lb.select(&workers, &addr), 2);
        assert_eq!(lb.select(&workers, &addr), 0);
    }

    #[test]
    fn test_least_connections() {
        let workers = make_workers(3);
        workers[0].conn_count.store(10, Ordering::Relaxed);
        workers[1].conn_count.store(2, Ordering::Relaxed);
        workers[2].conn_count.store(5, Ordering::Relaxed);

        let addr: NetworkAddress = "tcp://127.0.0.1:10000".parse().unwrap();
        let lb = Balancer::new(LoadBalancing::LeastConnections);
        assert_eq!(lb.select(&workers, &addr), 1);
    }

    #[test]
    fn test_source_addr_hash_deterministic() {
        let workers = make_workers(4);
        let addr1: NetworkAddress = "tcp://127.0.0.1:50001".parse().unwrap();
        let addr2: NetworkAddress = "tcp://192.168.1.10:50002".parse().unwrap();
        let lb = Balancer::new(LoadBalancing::SourceAddrHash);

        let idx1 = lb.select(&workers, &addr1);
        assert_eq!(idx1, lb.select(&workers, &addr1));
        assert!(idx1 < 4);
        assert!(lb.select(&workers, &addr2) < 4);
    }
}
