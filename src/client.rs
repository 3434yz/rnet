use crate::balancer::Balancer;
use crate::engine::EngineHandler;
use crate::event_loop::EventLoop;
use crate::gfd::Gfd;
use crate::handler::{Action, EventHandler};
use crate::logger::LoggerHandle;
use crate::options::{Options, get_core_ids};
use crate::socket_addr::NetworkAddress;
use crate::worker::WorkerPool;

use std::net::{TcpStream, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;
use std::{io, thread};

pub struct ClientBuilder {
    lb_policy: Option<Balancer>,
}

impl ClientBuilder {
    pub fn new() -> Self {
        Self { lb_policy: None }
    }

    pub fn builder() -> Self {
        Self::new()
    }

    pub fn load_balancer(mut self, lb: Balancer) -> Self {
        self.lb_policy = Some(lb);
        self
    }

    pub fn build<H>(self, options: Options) -> io::Result<Client<H>>
    where
        H: EventHandler,
    {
        let logger = options.build_logger()?;
        let options = Arc::new(options);
        let engine_handler = Arc::new(EngineHandler::new(logger.clone()));
        let (handler, action) = H::init(engine_handler.clone(), options.clone());

        if action == Action::Shutdown {
            return Err(io::Error::new(
                io::ErrorKind::Other,
                "Client init action is Shutdown",
            ));
        }

        let lb = Arc::new(self.lb_policy.unwrap_or_else(|| Balancer::new(options.lb)));
        engine_handler.set_balancer(lb);

        Ok(Client {
            handler: Arc::new(handler),
            options,
            handle: engine_handler,
            logger,
            worker_pool: None,
            threads: Vec::new(),
            started: false,
            stopped: AtomicBool::new(false),
        })
    }
}

impl Default for ClientBuilder {
    fn default() -> Self {
        Self::new()
    }
}

/// Event-driven network client mirroring `gnet.Client`.
///
/// Manages its own pool of `EventLoop`s and allows dialing TCP, Unix, and UDP
/// connections whose I/O events are dispatched to the provided [`EventHandler`].
pub struct Client<H: EventHandler> {
    handler: Arc<H>,
    options: Arc<Options>,
    handle: Arc<EngineHandler>,
    logger: LoggerHandle,
    worker_pool: Option<Arc<WorkerPool>>,
    threads: Vec<thread::JoinHandle<()>>,
    started: bool,
    stopped: AtomicBool,
}

impl<H: EventHandler> Client<H> {
    pub fn builder() -> ClientBuilder {
        ClientBuilder::new()
    }

    /// Start the client's background event loops and worker pool.
    pub fn start(&mut self) -> io::Result<()> {
        if self.started {
            return Ok(());
        }

        let cores = get_core_ids(Some(self.options.num_event_loop));
        self.logger.info(format_args!(
            "Client starting with {} IO event loops...",
            cores.len()
        ));

        let worker_count = self.options.num_workers.unwrap_or(cores.len());
        let worker_pool = WorkerPool::with_logger(worker_count, self.logger.clone());
        self.handle.set_worker_pool(worker_pool.clone());
        self.worker_pool = Some(worker_pool);

        let mut workers = Vec::with_capacity(cores.len());
        let mut pending = Vec::with_capacity(cores.len());

        for (loop_id, core_id) in cores.into_iter().enumerate() {
            let (urgent_sender, urgent_receiver) = crossbeam::channel::unbounded();
            let (common_sender, common_receiver) = crossbeam::channel::unbounded();
            let conn_count = Arc::new(AtomicUsize::new(0));
            let event_loop = EventLoop::new(
                loop_id as u8,
                self.options.clone(),
                self.handler.clone(),
                self.handle.clone(),
                self.logger.clone(),
                urgent_sender,
                urgent_receiver,
                common_sender,
                common_receiver,
                conn_count,
            )?;

            workers.push(event_loop.handle());
            pending.push((event_loop, core_id));
        }

        self.handle.set_workers(workers);

        let lock_os_thread = self.options.lock_os_thread;
        for (mut event_loop, _core_id) in pending {
            let log = self.logger.clone();
            let loop_id = event_loop.loop_id;
            let _lock_flag = lock_os_thread;
            let t = thread::spawn(move || {
                #[cfg(target_os = "linux")]
                if _lock_flag && !core_affinity::set_for_current(_core_id) {
                    log.warn(format_args!(
                        "Client EventLoop {} failed to pin to core",
                        loop_id
                    ));
                }
                if let Err(e) = event_loop.run() {
                    log.error(format_args!("Client EventLoop {} failed: {}", loop_id, e));
                }
            });
            self.threads.push(t);
        }

        self.started = true;
        self.handle.mark_ready();
        Ok(())
    }

    pub fn handler(&self) -> Arc<EngineHandler> {
        self.handle.clone()
    }

    pub fn count_connections(&self) -> usize {
        self.handle.count_connections()
    }

    /// Dial a remote endpoint (`tcp://...`, `udp://...`, or `unix://...`) and enroll it.
    pub fn dial(&self, addr: &str) -> io::Result<Gfd> {
        let net_addr: NetworkAddress = addr.parse()?;
        self.dial_addr(net_addr, None)
    }

    /// Dial a remote endpoint with a connect timeout (applies to TCP).
    pub fn dial_timeout(&self, addr: &str, timeout: Duration) -> io::Result<Gfd> {
        let net_addr: NetworkAddress = addr.parse()?;
        self.dial_addr(net_addr, Some(timeout))
    }

    pub fn dial_addr(&self, addr: NetworkAddress, timeout: Option<Duration>) -> io::Result<Gfd> {
        if !self.started {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "client has not been started; call client.start() first",
            ));
        }

        match addr {
            NetworkAddress::Tcp(sa) => {
                let stream = match timeout {
                    Some(t) => TcpStream::connect_timeout(&sa, t)?,
                    None => TcpStream::connect(sa)?,
                };
                self.handle.enroll_tcp(stream)
            }
            NetworkAddress::Udp(sa) => {
                let bind_addr = if sa.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" };
                let udp = UdpSocket::bind(bind_addr)?;
                self.handle.enroll_udp(udp, sa)
            }
            #[cfg(unix)]
            NetworkAddress::Unix(path) => {
                let stream = std::os::unix::net::UnixStream::connect(&path)?;
                self.handle.enroll_unix(stream)
            }
        }
    }

    pub fn enroll_tcp(&self, stream: TcpStream) -> io::Result<Gfd> {
        self.handle.enroll_tcp(stream)
    }

    #[cfg(unix)]
    pub fn enroll_unix(&self, stream: std::os::unix::net::UnixStream) -> io::Result<Gfd> {
        self.handle.enroll_unix(stream)
    }

    pub fn enroll_udp(&self, socket: UdpSocket, peer_addr: std::net::SocketAddr) -> io::Result<Gfd> {
        self.handle.enroll_udp(socket, peer_addr)
    }

    /// Gracefully shut down all event loops, close active connections, and stop the worker pool.
    pub fn stop(&mut self) {
        if self.stopped.swap(true, Ordering::SeqCst) {
            return;
        }
        self.handle.shutdown();

        for t in self.threads.drain(..) {
            let _ = t.join();
        }
        if let Some(pool) = self.worker_pool.take() {
            pool.shutdown();
        }
        if self.started {
            self.handler.on_shutdown();
        }
    }
}

impl<H: EventHandler> Drop for Client<H> {
    fn drop(&mut self) {
        self.stop();
    }
}
