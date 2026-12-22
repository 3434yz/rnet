use crate::acceptor::{Acceptor, AcceptorHandle};
use crate::balancer::Balancer;
use crate::command::{AsyncCallback, Command, ExecuteCallback};
use crate::connection::Connection;
use crate::event_loop::{EventLoop, EventLoopHandle};
use crate::gfd::Gfd;
use crate::handler::{Action, EventHandler};
use crate::listener::Listener;
use crate::logger::LoggerHandle;
use crate::options::{Options, get_core_ids};
use crate::socket::Socket;
use crate::socket_addr::NetworkAddress;
use crate::worker::WorkerPool;

use bytes::Bytes;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;
use std::{io, thread};

pub struct EngineBuilder {
    addrs: Option<Vec<NetworkAddress>>,
    lb_policy: Option<Balancer>,
}

impl EngineBuilder {
    pub fn builder() -> Self {
        Self {
            lb_policy: None,
            addrs: None,
        }
    }

    pub fn build<H>(self, options: Options) -> io::Result<(Engine<H>, Arc<EngineHandler>)>
    where
        H: EventHandler,
    {
        let addrs = self.addrs.ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "Engine address is required")
        })?;
        if addrs.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Engine requires at least one address",
            ));
        }

        let logger = options.build_logger()?;
        let options = Arc::new(options);
        let engine_handler = Arc::new(EngineHandler::new(logger.clone()));
        let (handler, action) = H::init(engine_handler.clone(), options.clone());

        if action == Action::Shutdown {
            return Err(io::Error::new(
                io::ErrorKind::Other,
                "Engine init action is Shutdown",
            ));
        }

        let lb_policy = self
            .lb_policy
            .unwrap_or_else(|| Balancer::new(options.lb));

        let engine = Engine {
            address: addrs,
            options,
            handler: Some(Arc::new(handler)),
            lb_policy: Some(Arc::new(lb_policy)),
            handle: engine_handler.clone(),
            logger,
        };
        Ok((engine, engine_handler))
    }

    pub fn address(mut self, addrs: Vec<NetworkAddress>) -> Self {
        self.addrs = Some(addrs);
        self
    }

    pub fn load_balancer(mut self, lb: Balancer) -> Self {
        self.lb_policy = Some(lb);
        self
    }
}

pub struct EngineHandler {
    acceptor: OnceLock<AcceptorHandle>,
    pub(crate) eventloops: OnceLock<Vec<Arc<EventLoopHandle>>>,
    worker_pool: OnceLock<Arc<WorkerPool>>,
    balancer: OnceLock<Arc<Balancer>>,
    bound_addrs: OnceLock<Vec<NetworkAddress>>,
    ready: (Mutex<bool>, Condvar),
    shutdown_flag: AtomicBool,
    logger: LoggerHandle,
}

impl std::fmt::Debug for EngineHandler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EngineHandler")
            .field("event_loops", &self.num_event_loops())
            .field("connections", &self.count_connections())
            .field("shutdown", &self.is_shutdown())
            .finish()
    }
}

impl EngineHandler {
    pub(crate) fn new(logger: LoggerHandle) -> Self {
        Self {
            acceptor: OnceLock::new(),
            eventloops: OnceLock::new(),
            worker_pool: OnceLock::new(),
            balancer: OnceLock::new(),
            bound_addrs: OnceLock::new(),
            ready: (Mutex::new(false), Condvar::new()),
            shutdown_flag: AtomicBool::new(false),
            logger,
        }
    }

    pub(crate) fn set_acceptor(&self, acceptor: AcceptorHandle) {
        let _ = self.acceptor.set(acceptor);
    }

    pub(crate) fn set_workers(&self, eventloops: Vec<Arc<EventLoopHandle>>) {
        let _ = self.eventloops.set(eventloops);
    }

    pub(crate) fn set_worker_pool(&self, pool: Arc<WorkerPool>) {
        let _ = self.worker_pool.set(pool);
    }

    pub(crate) fn set_balancer(&self, balancer: Arc<Balancer>) {
        let _ = self.balancer.set(balancer);
    }

    pub(crate) fn set_bound_addrs(&self, addrs: Vec<NetworkAddress>) {
        let _ = self.bound_addrs.set(addrs);
    }

    pub(crate) fn mark_ready(&self) {
        let (lock, cvar) = &self.ready;
        let mut started = lock.lock().unwrap();
        *started = true;
        cvar.notify_all();
    }

    /// Block until the engine/client has bound its listeners and started all event loops.
    pub fn wait_ready(&self) {
        let (lock, cvar) = &self.ready;
        let mut started = lock.lock().unwrap();
        while !*started && !self.is_shutdown() {
            started = cvar.wait(started).unwrap();
        }
    }

    /// Wait up to `timeout` for the engine/client to become ready. Returns `true` if ready.
    pub fn wait_ready_timeout(&self, timeout: Duration) -> bool {
        let (lock, cvar) = &self.ready;
        let started = lock.lock().unwrap();
        if *started {
            return true;
        }
        let (started, _) = cvar
            .wait_timeout_while(started, timeout, |s| !*s && !self.is_shutdown())
            .unwrap();
        *started
    }

    /// Return the actual bound listener addresses (useful when binding to port `:0`).
    pub fn local_addrs(&self) -> Vec<NetworkAddress> {
        self.bound_addrs.get().cloned().unwrap_or_default()
    }

    pub fn num_event_loops(&self) -> usize {
        self.eventloops.get().map_or(0, Vec::len)
    }

    /// Total number of active connections across all event loops (gnet's `CountConnections`).
    pub fn count_connections(&self) -> usize {
        self.eventloops.get().map_or(0, |loops| {
            loops.iter().map(|el| el.connection_count()).sum()
        })
    }

    pub fn is_shutdown(&self) -> bool {
        self.shutdown_flag.load(Ordering::SeqCst)
    }

    pub fn logger(&self) -> &LoggerHandle {
        &self.logger
    }

    pub fn send_command(&self, gfd: Gfd, command: Command) {
        let _ = self.try_send_command(gfd, command);
    }

    pub fn try_send_command(&self, gfd: Gfd, command: Command) -> io::Result<()> {
        let eventloops = self.eventloops.get().ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotConnected, "engine is not running")
        })?;
        let idx = gfd.event_loop_index();
        let eventloop = eventloops.get(idx).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid event loop index {}", idx),
            )
        })?;
        let priority = command.priority();
        if eventloop.trigger(priority, command)? {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "failed to deliver command to event loop",
            ))
        }
    }

    /// Asynchronously write bytes to a connection from any thread.
    #[inline]
    pub fn async_write(&self, gfd: Gfd, data: Bytes) -> io::Result<()> {
        self.try_send_command(gfd, Command::AsyncWrite(gfd, data))
    }

    /// Asynchronously write bytes to a connection with a completion callback run on its EventLoop.
    pub fn async_write_with_callback<F>(&self, gfd: Gfd, data: Bytes, cb: F) -> io::Result<()>
    where
        F: FnOnce(&mut Connection, io::Result<()>) + Send + 'static,
    {
        let cb: AsyncCallback = Box::new(cb);
        self.try_send_command(gfd, Command::AsyncWriteCb(Box::new((gfd, data, cb))))
    }

    /// Asynchronously write multiple byte buffers (vectored) to a connection.
    pub fn async_writev(&self, gfd: Gfd, bufs: Vec<Bytes>) -> io::Result<()> {
        self.try_send_command(gfd, Command::AsyncWritev(Box::new((gfd, bufs, None))))
    }

    /// Asynchronously write multiple byte buffers with a completion callback.
    pub fn async_writev_with_callback<F>(
        &self,
        gfd: Gfd,
        bufs: Vec<Bytes>,
        cb: F,
    ) -> io::Result<()>
    where
        F: FnOnce(&mut Connection, io::Result<()>) + Send + 'static,
    {
        let cb: AsyncCallback = Box::new(cb);
        self.try_send_command(gfd, Command::AsyncWritev(Box::new((gfd, bufs, Some(cb)))))
    }

    /// Asynchronously close a connection identified by `gfd`.
    pub fn async_close(&self, gfd: Gfd) -> io::Result<()> {
        self.try_send_command(gfd, Command::Close(gfd))
    }

    /// Wake a connection on its EventLoop, invoking `EventHandler::on_traffic`.
    pub fn wake(&self, gfd: Gfd) -> io::Result<()> {
        self.try_send_command(gfd, Command::Wake(gfd))
    }

    /// Wake a connection with a callback executed before `EventHandler::on_traffic`.
    pub fn wake_with_callback<F>(&self, gfd: Gfd, cb: F) -> io::Result<()>
    where
        F: FnOnce(&mut Connection, io::Result<()>) + Send + 'static,
    {
        let cb: AsyncCallback = Box::new(cb);
        self.try_send_command(gfd, Command::WakeCb(Box::new((gfd, cb))))
    }

    /// Execute an arbitrary closure safely on the connection's owning EventLoop thread.
    pub fn execute<F>(&self, gfd: Gfd, f: F) -> io::Result<()>
    where
        F: FnOnce(&mut Connection) -> Action + Send + 'static,
    {
        let f: ExecuteCallback = Box::new(f);
        self.try_send_command(gfd, Command::Execute(Box::new((gfd, f))))
    }

    /// Submit a blocking/CPU task to this engine's sharded `WorkerPool`.
    pub fn submit<F>(&self, f: F, shard_idx: usize)
    where
        F: FnOnce() + Send + 'static,
    {
        if let Some(pool) = self.worker_pool.get() {
            pool.submit(f, shard_idx);
        } else {
            self.logger
                .warn(format_args!("WorkerPool is not initialized on this engine"));
        }
    }

    /// Enroll an already-connected [`Socket`] into an EventLoop (corresponding to gnet's `Enroll`).
    pub fn enroll(
        &self,
        socket: Socket,
        local_addr: NetworkAddress,
        peer_addr: NetworkAddress,
    ) -> io::Result<Gfd> {
        let eventloops = self.eventloops.get().ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotConnected, "engine is not running")
        })?;
        if eventloops.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "no event loops available",
            ));
        }

        let idx = if let Some(lb) = self.balancer.get() {
            lb.select(eventloops, &peer_addr)
        } else {
            0
        };
        let handle = &eventloops[idx % eventloops.len()];

        let (tx, rx) = crossbeam::channel::bounded(1);
        let cmd = Command::register(socket, local_addr, peer_addr, Some(tx));
        if !handle.trigger(cmd.priority(), cmd)? {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "event loop unavailable during enroll",
            ));
        }

        rx.recv().map_err(|_| {
            io::Error::new(
                io::ErrorKind::BrokenPipe,
                "event loop dropped registration ack",
            )
        })?
    }

    /// Enroll a standard TCP stream into this engine's event loops.
    pub fn enroll_tcp(&self, stream: std::net::TcpStream) -> io::Result<Gfd> {
        stream.set_nonblocking(true)?;
        let local_addr = NetworkAddress::Tcp(stream.local_addr()?);
        let peer_addr = NetworkAddress::Tcp(stream.peer_addr()?);
        let mio_stream = mio::net::TcpStream::from_std(stream);
        self.enroll(Socket::Tcp(mio_stream), local_addr, peer_addr)
    }

    /// Enroll a standard Unix stream into this engine's event loops.
    #[cfg(unix)]
    pub fn enroll_unix(&self, stream: std::os::unix::net::UnixStream) -> io::Result<Gfd> {
        stream.set_nonblocking(true)?;
        let local_addr = stream
            .local_addr()
            .ok()
            .and_then(|a| NetworkAddress::try_from(a).ok())
            .unwrap_or_else(|| NetworkAddress::Unix(std::path::PathBuf::from("unnamed_unix")));
        let peer_addr = stream
            .peer_addr()
            .ok()
            .and_then(|a| NetworkAddress::try_from(a).ok())
            .unwrap_or_else(|| NetworkAddress::Unix(std::path::PathBuf::from("unnamed_unix")));
        let mio_stream = mio::net::UnixStream::from_std(stream);
        self.enroll(Socket::Unix(mio_stream), local_addr, peer_addr)
    }

    /// Enroll a connected standard UDP socket into this engine's event loops.
    pub fn enroll_udp(
        &self,
        socket: std::net::UdpSocket,
        peer_addr: SocketAddr,
    ) -> io::Result<Gfd> {
        socket.set_nonblocking(true)?;
        socket.connect(peer_addr)?;
        let local_addr = NetworkAddress::Udp(socket.local_addr()?);
        let mio_udp = mio::net::UdpSocket::from_std(socket);
        self.enroll(
            Socket::UdpConnected(mio_udp),
            local_addr,
            NetworkAddress::Udp(peer_addr),
        )
    }

    pub fn shutdown(&self) {
        if self.shutdown_flag.swap(true, Ordering::SeqCst) {
            return;
        }
        if let Some(acceptor) = self.acceptor.get() {
            acceptor.shutdown();
        }
        if let Some(eventloops) = self.eventloops.get() {
            for eventloop in eventloops {
                eventloop.shutdown();
            }
        }
        let (_, cvar) = &self.ready;
        cvar.notify_all();
    }
}

pub struct Engine<H: EventHandler> {
    handler: Option<Arc<H>>,
    address: Vec<NetworkAddress>,
    options: Arc<Options>,
    lb_policy: Option<Arc<Balancer>>,
    handle: Arc<EngineHandler>,
    logger: LoggerHandle,
}

impl<H> Engine<H>
where
    H: EventHandler,
{
    pub fn run(&mut self) -> io::Result<()> {
        let cores = get_core_ids(Some(self.options.num_event_loop));
        self.logger.info(format_args!(
            "Engine starting with {} IO workers...",
            cores.len()
        ));

        let res = if self.options.reuse_port {
            self.run_reuse_port(cores)
        } else {
            self.run_user_lb(cores)
        };

        if let Some(handler) = self.handler.as_ref() {
            handler.on_shutdown();
        }

        res
    }

    fn run_user_lb(&mut self, cores: Vec<core_affinity::CoreId>) -> io::Result<()> {
        self.logger
            .info(format_args!("Engine running user-space load balancing"));

        let listeners = self
            .address
            .iter()
            .map(|addr| Listener::bind(addr.clone(), self.options.clone()))
            .collect::<io::Result<Vec<Listener>>>()?;

        let bound_addrs: Vec<NetworkAddress> = listeners
            .iter()
            .filter_map(|l| l.local_addr().ok())
            .collect();
        self.handle.set_bound_addrs(bound_addrs);

        let mut stream_listeners = Vec::new();
        let mut udp_listeners = Vec::new();
        for l in listeners {
            if l.is_udp() {
                udp_listeners.push(l);
            } else {
                stream_listeners.push(l);
            }
        }

        let worker_count = self.options.num_workers.unwrap_or(cores.len());
        let worker_pool = WorkerPool::with_logger(worker_count, self.logger.clone());
        self.handle.set_worker_pool(worker_pool.clone());

        let balancer = self
            .lb_policy
            .take()
            .unwrap_or_else(|| Arc::new(Balancer::new(self.options.lb)));
        self.handle.set_balancer(balancer.clone());

        let mut workers = Vec::with_capacity(cores.len());
        let mut pending = Vec::with_capacity(cores.len());
        let handler = self.handler.as_ref().unwrap().clone();

        for (loop_id, core_id) in cores.into_iter().enumerate() {
            let (urgent_sender, urgent_receiver) = crossbeam::channel::unbounded();
            let (common_sender, common_receiver) = crossbeam::channel::unbounded();
            let conn_count = Arc::new(AtomicUsize::new(0));
            let mut event_loop = EventLoop::new(
                loop_id as u8,
                self.options.clone(),
                handler.clone(),
                self.handle.clone(),
                self.logger.clone(),
                urgent_sender,
                urgent_receiver,
                common_sender,
                common_receiver,
                conn_count,
            )?;

            if loop_id == 0 && !udp_listeners.is_empty() {
                event_loop = event_loop.listener(std::mem::take(&mut udp_listeners)).build()?;
            }

            workers.push(event_loop.handle());
            pending.push((event_loop, core_id));
        }

        self.handle.set_workers(workers.clone());

        let mut threads = Vec::with_capacity(pending.len() + 1);
        let lock_os_thread = self.options.lock_os_thread;

        for (mut event_loop, _core_id) in pending {
            let log = self.logger.clone();
            let loop_id = event_loop.loop_id;
            let _lock_flag = lock_os_thread;
            let t = thread::spawn(move || {
                #[cfg(target_os = "linux")]
                if _lock_flag && !core_affinity::set_for_current(_core_id) {
                    log.warn(format_args!(
                        "EventLoop {} failed to pin to core",
                        loop_id
                    ));
                }
                if let Err(e) = event_loop.run() {
                    log.error(format_args!("EventLoop {} failed: {}", loop_id, e));
                }
            });
            threads.push(t);
        }

        if !stream_listeners.is_empty() {
            // Re-wrap a fresh balancer sharing the policy for Acceptor
            let acceptor_balancer = Balancer::new(self.options.lb);
            // If a custom balancer was set via EngineBuilder, use a thin Arc wrapper!
            let _ = acceptor_balancer;
            let acceptor_lb = Balancer::custom(SharedBalancer(balancer));
            let (mut acceptor, acceptor_handle) =
                Acceptor::new(stream_listeners, workers, acceptor_lb, self.logger.clone())?;
            self.handle.set_acceptor(acceptor_handle);

            let log = self.logger.clone();
            log.info(format_args!("Starting Acceptor thread..."));
            let acceptor_thread = thread::spawn(move || {
                if let Err(e) = acceptor.run() {
                    log.error(format_args!("Acceptor failed: {}", e));
                }
            });
            threads.push(acceptor_thread);
        }

        self.handle.mark_ready();

        for t in threads {
            let _ = t.join();
        }

        worker_pool.shutdown();
        Ok(())
    }

    fn run_reuse_port(&mut self, cores: Vec<core_affinity::CoreId>) -> io::Result<()> {
        self.logger
            .info(format_args!("Engine running kernel SO_REUSEPORT load balancing"));

        let worker_count = self.options.num_workers.unwrap_or(cores.len());
        let worker_pool = WorkerPool::with_logger(worker_count, self.logger.clone());
        self.handle.set_worker_pool(worker_pool.clone());

        let balancer = self
            .lb_policy
            .take()
            .unwrap_or_else(|| Arc::new(Balancer::new(self.options.lb)));
        self.handle.set_balancer(balancer);

        let handler = self.handler.as_ref().expect("Handler is none").clone();
        struct PendingLoop<H: EventHandler> {
            el: EventLoop<H>,
            core_id: core_affinity::CoreId,
            handle: Arc<EventLoopHandle>,
        }

        let mut pending = Vec::with_capacity(cores.len());
        let mut resolved_addrs: Option<Vec<NetworkAddress>> = None;

        for (loop_id, core_id) in cores.into_iter().enumerate() {
            let (urgent_sender, urgent_receiver) = crossbeam::channel::unbounded();
            let (common_sender, common_receiver) = crossbeam::channel::unbounded();

            let target_addrs = resolved_addrs.as_ref().unwrap_or(&self.address);
            let listeners = target_addrs
                .iter()
                .map(|addr| Listener::bind(addr.clone(), self.options.clone()))
                .collect::<io::Result<Vec<_>>>()?;

            if resolved_addrs.is_none() {
                let bound: Vec<NetworkAddress> = listeners
                    .iter()
                    .filter_map(|l| l.local_addr().ok())
                    .collect();
                self.handle.set_bound_addrs(bound.clone());
                resolved_addrs = Some(bound);
            }

            let conn_count = Arc::new(AtomicUsize::new(0));
            let event_loop = EventLoop::new(
                loop_id as u8,
                self.options.clone(),
                handler.clone(),
                self.handle.clone(),
                self.logger.clone(),
                urgent_sender,
                urgent_receiver,
                common_sender,
                common_receiver,
                conn_count,
            )?
            .listener(listeners)
            .build()?;

            let handle = event_loop.handle();
            pending.push(PendingLoop {
                el: event_loop,
                core_id,
                handle,
            });
        }

        let registry: Vec<Arc<EventLoopHandle>> =
            pending.iter().map(|p| p.handle.clone()).collect();
        self.handle.set_workers(registry);

        let mut threads = Vec::with_capacity(pending.len());
        let lock_os_thread = self.options.lock_os_thread;

        for p in pending {
            let mut el = p.el;
            let _core_id = p.core_id;
            let _loop_id = el.loop_id;
            let _lock_flag = lock_os_thread;
            let log = self.logger.clone();
            let t = thread::spawn(move || {
                #[cfg(target_os = "linux")]
                if _lock_flag && !core_affinity::set_for_current(_core_id) {
                    log.warn(format_args!(
                        "EventLoop {} failed to pin to core",
                        _loop_id
                    ));
                }
                if let Err(e) = el.run() {
                    log.error(format_args!("EventLoop {} failed: {}", _loop_id, e));
                }
            });
            threads.push(t);
        }

        self.handle.mark_ready();

        for t in threads {
            let _ = t.join();
        }

        worker_pool.shutdown();
        Ok(())
    }
}

struct SharedBalancer(Arc<Balancer>);

impl crate::balancer::LoadBalancer for SharedBalancer {
    fn select(
        &self,
        workers: &[Arc<EventLoopHandle>],
        peer_addr: &NetworkAddress,
    ) -> usize {
        self.0.select(workers, peer_addr)
    }
}

#[cfg(test)]
mod tests {
    use crate::connection::Connection;
    use crate::engine::{EngineBuilder, EngineHandler};
    use crate::handler::{Action, EventHandler};
    use crate::options::{LoadBalancing, Options};

    use std::io::{Read, Write};
    use std::net::TcpStream;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;
    use std::time::Duration;

    struct EchoTestServer {
        shutdown_called: Arc<AtomicBool>,
    }

    static TEST_SHUTDOWN: AtomicBool = AtomicBool::new(false);

    impl EventHandler for EchoTestServer {
        fn init(_engine: Arc<EngineHandler>, _options: Arc<Options>) -> (Self, Action) {
            TEST_SHUTDOWN.store(false, Ordering::SeqCst);
            (
                Self {
                    shutdown_called: Arc::new(AtomicBool::new(false)),
                },
                Action::None,
            )
        }

        fn on_traffic(&self, conn: &mut Connection) -> Action {
            if let Some(data) = conn.next_contiguous(None) {
                let _ = conn.write_bytes(data.freeze());
            }
            Action::None
        }

        fn on_shutdown(&self) {
            self.shutdown_called.store(true, Ordering::SeqCst);
            TEST_SHUTDOWN.store(true, Ordering::SeqCst);
        }
    }

    #[test]
    fn run_reuse_port_echo_and_shutdown() {
        let mut options = Options::builder()
            .reuse_port(true)
            .reuse_addr(true)
            .num_event_loop(2)
            .build();

        let addrs = vec!["tcp://127.0.0.1:0"];
        let net_socket_addrs = options.normalize(&addrs).unwrap();

        let (mut engine, handler) = EngineBuilder::builder()
            .address(net_socket_addrs)
            .build::<EchoTestServer>(options)
            .unwrap();

        let t = thread::spawn(move || {
            engine.run().expect("run failed");
        });

        assert!(handler.wait_ready_timeout(Duration::from_secs(3)));
        let bound = handler.local_addrs();
        let addr = bound[0].as_socket_addr().unwrap();

        let mut client = TcpStream::connect(addr).unwrap();
        client.write_all(b"ping-reuse").unwrap();
        let mut buf = [0u8; 10];
        client.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"ping-reuse");

        drop(client);
        handler.shutdown();
        t.join().unwrap();
    }

    #[test]
    fn run_user_lb_echo_and_shutdown() {
        let mut options = Options::builder()
            .lb(LoadBalancing::RoundRobin)
            .reuse_addr(true)
            .num_event_loop(2)
            .build();

        let addrs = vec!["tcp://127.0.0.1:0"];
        let net_socket_addrs = options.normalize(&addrs).unwrap();

        let (mut engine, handler) = EngineBuilder::builder()
            .address(net_socket_addrs)
            .build::<EchoTestServer>(options)
            .unwrap();

        let t = thread::spawn(move || {
            engine.run().expect("run failed");
        });

        assert!(handler.wait_ready_timeout(Duration::from_secs(3)));
        let bound = handler.local_addrs();
        let addr = bound[0].as_socket_addr().unwrap();

        let mut client = TcpStream::connect(addr).unwrap();
        client.write_all(b"ping-userlb").unwrap();
        let mut buf = [0u8; 11];
        client.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"ping-userlb");

        drop(client);
        handler.shutdown();
        t.join().unwrap();
    }
}
