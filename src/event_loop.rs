use crate::command::{Command, Priority};
use crate::connection::Connection;
use crate::engine::EngineHandler;
use crate::gfd::Gfd;
use crate::handler::{Action, EventHandler, TickContext};
use crate::listener::Listener;
use crate::logger::LoggerHandle;
use crate::options::Options;
use crate::poller::{Poller, Waker};
use crate::socket::Socket;
use crate::socket_addr::NetworkAddress;

use bytes::BytesMut;
use crossbeam::channel::{Receiver, Sender, TryRecvError};
use mio::event::Event;
use mio::{Events, Token};
use slab::Slab;

use std::cell::RefCell;
use std::io::{self, Read, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const EVENTS_CAP: usize = 1024;
const MAX_POLL_EVENT_CAP: usize = 1024;
const MAX_ASYNC_TASK_ONE_TIME: usize = 1024;
const MAX_CONN_POOL_SIZE: usize = 1024;
const UDP_MAX_DATAGRAM: usize = 65536;

const IO_MAX: usize = 1024;

thread_local! {
    static IO_SLICES: RefCell<Vec<io::IoSlice<'static>>> = RefCell::new(Vec::with_capacity(IO_MAX));
}

enum IoStatus {
    Completed,
    Yield,
    Closed(bool, Option<io::Error>),
    Shutdown,
}

#[derive(Clone, Debug)]
pub struct EventLoopHandle {
    pub idx: usize,
    pub urgent_sender: Sender<Command>,
    pub common_sender: Sender<Command>,
    pub waker: Arc<Waker>,
    pub conn_count: Arc<AtomicUsize>,
    pub(crate) is_polling: Arc<AtomicBool>,
}

impl EventLoopHandle {
    pub fn new(
        idx: usize,
        urgent_sender: Sender<Command>,
        common_sender: Sender<Command>,
        waker: Arc<Waker>,
        conn_count: Arc<AtomicUsize>,
    ) -> Self {
        Self {
            idx,
            urgent_sender,
            common_sender,
            waker,
            conn_count,
            is_polling: Arc::new(AtomicBool::new(false)),
        }
    }

    pub(crate) fn shutdown(&self) {
        let command = Command::Shutdown;
        let priority = Command::Shutdown.priority();
        let _ = self.trigger(priority, command);
    }

    pub(crate) fn connection_count(&self) -> usize {
        self.conn_count.load(Ordering::Relaxed)
    }

    #[inline]
    pub(crate) fn trigger(&self, priority: Priority, command: Command) -> io::Result<bool> {
        let res = if priority > Priority::High && self.urgent_sender.len() >= MAX_POLL_EVENT_CAP {
            self.common_sender.send(command)
        } else {
            self.urgent_sender.send(command)
        };

        if res.is_err() {
            return Ok(false);
        }

        // Dekker memory barrier paired with `is_polling.store(true, SeqCst)` + queue re-check
        // in `EventLoop::run_loop`: skips kernel wake syscalls while the EventLoop is busy.
        std::sync::atomic::fence(Ordering::SeqCst);
        if self.is_polling.load(Ordering::SeqCst) {
            if self.waker.wake().is_err() {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

pub(crate) struct EventLoop<H>
where
    H: EventHandler,
{
    pub loop_id: u8,
    poll: Poller,
    listeners: Option<Vec<Listener>>,
    options: Arc<Options>,
    connections: Slab<Connection>,
    handler: Arc<H>,
    engine: Arc<EngineHandler>,
    logger: LoggerHandle,
    io_buffer: BytesMut,
    urgent_receiver: Receiver<Command>,
    common_receiver: Receiver<Command>,
    handle: Arc<EventLoopHandle>,
    connection_pool: Vec<Connection>,
    shutting_down: bool,
}

impl<H> EventLoop<H>
where
    H: EventHandler,
{
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        loop_id: u8,
        options: Arc<Options>,
        handler: Arc<H>,
        engine: Arc<EngineHandler>,
        logger: LoggerHandle,
        urgent_sender: Sender<Command>,
        urgent_receiver: Receiver<Command>,
        common_sender: Sender<Command>,
        common_receiver: Receiver<Command>,
        conn_count: Arc<AtomicUsize>,
    ) -> io::Result<Self> {
        let poll = Poller::new()?;
        let waker = Arc::new(Waker::new(poll.registry())?);
        let io_buffer = BytesMut::with_capacity(options.read_buffer_cap);
        let connections = Slab::new();

        let handle = EventLoopHandle::new(
            loop_id as usize,
            urgent_sender,
            common_sender,
            waker,
            conn_count,
        );
        let handle = Arc::new(handle);

        Ok(Self {
            loop_id,
            poll,
            listeners: None,
            connections,
            handler,
            engine,
            logger,
            io_buffer,
            urgent_receiver,
            common_receiver,
            handle,
            options,
            connection_pool: Vec::new(),
            shutting_down: false,
        })
    }

    pub(crate) fn listener(mut self, listeners: Vec<Listener>) -> Self {
        self.listeners = Some(listeners);
        self
    }

    pub(crate) fn build(mut self) -> io::Result<Self> {
        if let Some(listeners) = &mut self.listeners {
            for (i, listener) in listeners.iter_mut().enumerate() {
                self.poll
                    .register(listener, crate::poller::listener_token(i))?;
            }
        }
        Ok(self)
    }

    fn reregister(&mut self, key: usize) -> io::Result<()> {
        if let Some(conn) = self.connections.get_mut(key) {
            if conn.closed {
                return Ok(());
            }
            let need_write = conn.has_outbound_data();
            if need_write == conn.write_enabled {
                return Ok(());
            }
            if let Some(socket) = conn.socket.as_mut() {
                if need_write {
                    self.poll.enable_write(socket, Token(key))?;
                    conn.write_enabled = true;
                } else {
                    self.poll.disable_write(socket, Token(key))?;
                    conn.write_enabled = false;
                }
            }
        }
        Ok(())
    }

    fn reregister_dirty_connections(&mut self) -> io::Result<()> {
        let keys: Vec<usize> = self
            .connections
            .iter()
            .filter_map(|(k, c)| {
                if !c.closed && c.has_outbound_data() != c.write_enabled {
                    Some(k)
                } else {
                    None
                }
            })
            .collect();

        for key in keys {
            self.reregister(key)?;
        }
        Ok(())
    }

    pub(crate) fn handle(&self) -> Arc<EventLoopHandle> {
        self.handle.clone()
    }

    pub(crate) fn run(&mut self) -> io::Result<()> {
        match self.run_loop() {
            Err(ref e) if e.kind() == io::ErrorKind::Interrupted => Ok(()),
            other => other,
        }
    }

    fn trigger_global_shutdown(&mut self) -> io::Error {
        self.engine.shutdown();
        self.shutdown();
        io::Error::new(io::ErrorKind::Interrupted, "EventLoop Shutdown")
    }

    fn run_loop(&mut self) -> io::Result<()> {
        let mut events = Events::with_capacity(EVENTS_CAP);
        let mut next_tick = if self.options.ticker {
            let (delay, action) = {
                let mut ctx = TickContext {
                    loop_id: self.loop_id,
                    engine: &self.engine,
                    connections: &mut self.connections,
                };
                self.handler.on_tick(&mut ctx)
            };
            self.reregister_dirty_connections()?;
            if action == Action::Shutdown {
                return Err(self.trigger_global_shutdown());
            }
            if delay.is_zero() {
                None
            } else {
                Some(Instant::now() + delay)
            }
        } else {
            None
        };

        loop {
            if !self.urgent_receiver.is_empty() || !self.common_receiver.is_empty() {
                self.process_command()?;
            }

            let mut poll_has_pending =
                !self.urgent_receiver.is_empty() || !self.common_receiver.is_empty();

            let timeout = if poll_has_pending {
                Some(Duration::ZERO)
            } else {
                let next_timeout = if let Some(tick) = next_tick {
                    let now = Instant::now();
                    if now >= tick {
                        Some(Duration::ZERO)
                    } else {
                        Some(tick - now)
                    }
                } else {
                    None
                };

                if next_timeout != Some(Duration::ZERO) {
                    // Dekker protocol: reset waker and mark `is_polling = true` BEFORE re-checking
                    // queues so no wakeup can ever be lost while skipping syscalls during busy loops.
                    self.handle.waker.reset();
                    self.handle.is_polling.store(true, Ordering::SeqCst);
                    if !self.urgent_receiver.is_empty() || !self.common_receiver.is_empty() {
                        self.handle.is_polling.store(false, Ordering::Relaxed);
                        poll_has_pending = true;
                        Some(Duration::ZERO)
                    } else {
                        next_timeout
                    }
                } else {
                    Some(Duration::ZERO)
                }
            };

            let poll_res = self.poll.poll(&mut events, timeout);
            self.handle.is_polling.store(false, Ordering::Release);

            if let Err(e) = poll_res {
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e);
            }

            if poll_has_pending
                || !self.urgent_receiver.is_empty()
                || !self.common_receiver.is_empty()
            {
                self.process_command()?;
            }

            for event in events.iter() {
                let token = event.token();
                if token == crate::poller::WAKE_TOKEN {
                    self.process_command()?;
                } else if let Some(idx) = crate::poller::is_listener_token(token) {
                    self.accept_process(idx)?;
                } else {
                    self.process_io(token, event)?;
                }
            }

            if let Some(tick) = next_tick {
                if Instant::now() >= tick {
                    let (delay, action) = {
                        let mut ctx = TickContext {
                            loop_id: self.loop_id,
                            engine: &self.engine,
                            connections: &mut self.connections,
                        };
                        self.handler.on_tick(&mut ctx)
                    };
                    self.reregister_dirty_connections()?;

                    if action == Action::Shutdown {
                        return Err(self.trigger_global_shutdown());
                    }

                    next_tick = if delay.is_zero() {
                        None
                    } else {
                        Some(Instant::now() + delay)
                    };
                }
            }
        }
    }

    fn process_command(&mut self) -> io::Result<()> {
        for _ in 0..MAX_ASYNC_TASK_ONE_TIME {
            let command = match self.urgent_receiver.try_recv() {
                Ok(c) => c,
                Err(TryRecvError::Empty) => match self.common_receiver.try_recv() {
                    Ok(c) => c,
                    Err(_) => break,
                },
                Err(TryRecvError::Disconnected) => break,
            };

            match command {
                Command::None => {}
                Command::AsyncWrite(gfd, data) => {
                    if gfd.event_loop_index() != self.loop_id as usize {
                        self.logger.error(format_args!(
                            "Received AsyncWrite for wrong event loop {} (current: {})",
                            gfd.event_loop_index(),
                            self.loop_id
                        ));
                        continue;
                    }
                    let token = gfd.slab_index();
                    let Some(conn) = self.connections.get_mut(token) else {
                        continue;
                    };
                    if conn.gfd != gfd || conn.closed {
                        continue;
                    }

                    match conn.write_bytes(data) {
                        Ok(_) => self.reregister(token)?,
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            self.reregister(token)?;
                        }
                        Err(err) => {
                            self.close_connection(token, false, Some(err))?;
                        }
                    }
                }
                Command::AsyncWriteCb(boxed) => {
                    let (gfd, data, cb) = *boxed;
                    if gfd.event_loop_index() != self.loop_id as usize {
                        self.logger.error(format_args!(
                            "Received AsyncWriteCb for wrong event loop {} (current: {})",
                            gfd.event_loop_index(),
                            self.loop_id
                        ));
                        continue;
                    }
                    let token = gfd.slab_index();
                    let Some(conn) = self.connections.get_mut(token) else {
                        continue;
                    };
                    if conn.gfd != gfd || conn.closed {
                        continue;
                    }

                    let res = conn.write_bytes(data);
                    let mut fatal_err = None;
                    let cb_res = match res {
                        Ok(_) => Ok(()),
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => Err(e),
                        Err(e) => {
                            let clone_err = io::Error::new(e.kind(), e.to_string());
                            fatal_err = Some(e);
                            Err(clone_err)
                        }
                    };
                    cb(conn, cb_res);
                    if let Some(err) = fatal_err {
                        self.close_connection(token, false, Some(err))?;
                        continue;
                    }
                    self.reregister(token)?;
                }
                Command::AsyncWritev(boxed) => {
                    let (gfd, bufs, cb) = *boxed;
                    if gfd.event_loop_index() != self.loop_id as usize {
                        self.logger.error(format_args!(
                            "Received AsyncWritev for wrong event loop {} (current: {})",
                            gfd.event_loop_index(),
                            self.loop_id
                        ));
                        continue;
                    }
                    let token = gfd.slab_index();
                    let Some(conn) = self.connections.get_mut(token) else {
                        continue;
                    };
                    if conn.gfd != gfd || conn.closed {
                        continue;
                    }

                    let res = conn.write_vectored_bytes(&bufs);
                    let mut fatal_err = None;
                    let cb_res = match res {
                        Ok(_) => Ok(()),
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => Err(e),
                        Err(e) => {
                            let clone_err = io::Error::new(e.kind(), e.to_string());
                            fatal_err = Some(e);
                            Err(clone_err)
                        }
                    };
                    if let Some(cb) = cb {
                        cb(conn, cb_res);
                    }
                    if let Some(err) = fatal_err {
                        self.close_connection(token, false, Some(err))?;
                        continue;
                    }
                    self.reregister(token)?;
                }
                Command::Register(reg) => {
                    let crate::command::RegisterData {
                        socket,
                        local_addr,
                        peer_addr,
                        ack,
                    } = *reg;
                    self.register(socket, local_addr, peer_addr, ack)?;
                }
                Command::Close(gfd) => {
                    if gfd.event_loop_index() != self.loop_id as usize {
                        continue;
                    }
                    let token = gfd.slab_index();
                    let matches = self
                        .connections
                        .get(token)
                        .is_some_and(|c| c.gfd == gfd && !c.closed);
                    if matches {
                        self.close_connection(token, true, None)?;
                    }
                }
                Command::Wake(gfd) => {
                    if gfd.event_loop_index() != self.loop_id as usize {
                        continue;
                    }
                    let token = gfd.slab_index();
                    let action = {
                        let Some(conn) = self.connections.get_mut(token) else {
                            continue;
                        };
                        if conn.gfd != gfd || conn.closed {
                            continue;
                        }
                        self.handler.on_traffic(conn)
                    };
                    match action {
                        Action::None => self.reregister(token)?,
                        Action::Close => self.close_connection(token, true, None)?,
                        Action::Shutdown => return Err(self.trigger_global_shutdown()),
                    }
                }
                Command::WakeCb(boxed) => {
                    let (gfd, cb) = *boxed;
                    if gfd.event_loop_index() != self.loop_id as usize {
                        continue;
                    }
                    let token = gfd.slab_index();
                    let action = {
                        let Some(conn) = self.connections.get_mut(token) else {
                            continue;
                        };
                        if conn.gfd != gfd || conn.closed {
                            continue;
                        }
                        cb(conn, Ok(()));
                        self.handler.on_traffic(conn)
                    };
                    match action {
                        Action::None => self.reregister(token)?,
                        Action::Close => self.close_connection(token, true, None)?,
                        Action::Shutdown => return Err(self.trigger_global_shutdown()),
                    }
                }
                Command::Execute(boxed) => {
                    let (gfd, func) = *boxed;
                    if gfd.event_loop_index() != self.loop_id as usize {
                        continue;
                    }
                    let token = gfd.slab_index();
                    let action = {
                        let Some(conn) = self.connections.get_mut(token) else {
                            continue;
                        };
                        if conn.gfd != gfd || conn.closed {
                            continue;
                        }
                        func(conn)
                    };
                    match action {
                        Action::None => self.reregister(token)?,
                        Action::Close => self.close_connection(token, true, None)?,
                        Action::Shutdown => return Err(self.trigger_global_shutdown()),
                    }
                }
                Command::Read(key) => {
                    self.read_socket(key)?;
                }
                Command::Write(key) => {
                    self.write_socket(key)?;
                }
                Command::Shutdown => {
                    self.shutdown();
                    return Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "EventLoop Shutdown",
                    ));
                }
            }
        }
        Ok(())
    }

    fn accept_process(&mut self, idx: usize) -> io::Result<()> {
        let Some(listeners) = self.listeners.take() else {
            return Ok(());
        };

        let result = if let Some(listener) = listeners.get(idx) {
            if listener.is_udp() {
                self.process_udp_listener(listener)
            } else {
                self.process_stream_listener(listener)
            }
        } else {
            Ok(())
        };

        self.listeners = Some(listeners);
        result
    }

    fn process_stream_listener(&mut self, listener: &Listener) -> io::Result<()> {
        let local_addr = listener.local_addr()?;
        loop {
            match listener.accept() {
                Ok((socket, peer_addr)) => {
                    self.register(socket, local_addr.clone(), peer_addr, None)?;
                }
                Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(ref e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    self.logger.error(format_args!("Accept error: {}", e));
                    break;
                }
            }
        }
        Ok(())
    }

    fn process_udp_listener(&mut self, listener: &Listener) -> io::Result<()> {
        let local_addr = listener.local_addr()?;
        let max_batch_size = self.options.edge_triggered_io_chunk;
        let dgram_cap = self.options.read_buffer_cap.max(UDP_MAX_DATAGRAM);
        let mut bytes_read = 0;

        loop {
            if bytes_read >= max_batch_size {
                break;
            }

            self.io_buffer.clear();
            if self.io_buffer.capacity() < dgram_cap {
                self.io_buffer.reserve(dgram_cap);
            }
            unsafe { self.io_buffer.set_len(dgram_cap) };

            match listener.recv_from(&mut self.io_buffer[..dgram_cap]) {
                Ok((n, peer_socket_addr)) => {
                    bytes_read += n;
                    let packet = self.io_buffer.split_to(n);
                    self.io_buffer.clear();
                    let Some(responder) = listener.udp_responder(peer_socket_addr) else {
                        continue;
                    };
                    let gfd = Gfd::new(responder.fd(), self.loop_id, 0);
                    let peer_addr = NetworkAddress::Udp(peer_socket_addr);
                    let mut conn = self.acquire_connection(
                        gfd,
                        responder,
                        local_addr.clone(),
                        peer_addr,
                    );
                    conn.io_buffer = Some(packet);

                    let action = self.handler.on_traffic(&mut conn);

                    conn.socket = None;
                    conn.io_buffer = None;
                    conn.in_buffer = None;
                    self.recycle_connection(conn);

                    if action == Action::Shutdown {
                        return Err(self.trigger_global_shutdown());
                    }
                }
                Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(ref e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    self.logger.error(format_args!("UDP recv_from error: {}", e));
                    break;
                }
            }
        }
        Ok(())
    }

    fn acquire_connection(
        &mut self,
        gfd: Gfd,
        socket: Socket,
        local_addr: NetworkAddress,
        peer_addr: NetworkAddress,
    ) -> Connection {
        if let Some(mut c) = self.connection_pool.pop() {
            c.reset(
                gfd,
                socket,
                self.options.clone(),
                local_addr,
                peer_addr,
                self.handle.clone(),
            );
            c
        } else {
            Connection::new(
                gfd,
                socket,
                self.options.clone(),
                local_addr,
                peer_addr,
                self.handle.clone(),
            )
        }
    }

    fn recycle_connection(&mut self, mut conn: Connection) {
        conn.socket = None;
        conn.clear_context();
        conn.codec = None;
        if self.connection_pool.len() < MAX_CONN_POOL_SIZE {
            self.connection_pool.push(conn);
        }
    }

    fn process_io(&mut self, token: Token, event: &Event) -> io::Result<()> {
        let key = token.into();

        if (event.is_error() || event.is_read_closed())
            && (!event.is_readable() && !event.is_writable())
        {
            self.close_connection(key, false, None)?;
            return Ok(());
        }

        if event.is_error() || event.is_writable() {
            self.write_socket(key)?;
        }

        if event.is_error() || event.is_readable() {
            self.read_socket(key)?;
        }
        self.reregister(key)?;

        Ok(())
    }

    fn register(
        &mut self,
        mut socket: Socket,
        local_addr: NetworkAddress,
        peer_addr: NetworkAddress,
        ack: Option<crate::command::RegisterAck>,
    ) -> io::Result<()> {
        if let Err(e) = socket.apply_options(&self.options) {
            self.logger
                .warn(format_args!("apply_options failed for {}: {}", peer_addr, e));
        }

        let key = self.connections.vacant_key();
        let token = Token(key);

        if let Err(e) = self.poll.register(&mut socket, token) {
            if let Some(tx) = ack {
                let _ = tx.send(Err(io::Error::new(e.kind(), e.to_string())));
            }
            return Err(e);
        }

        let gfd = Gfd::new(socket.fd(), self.loop_id, key);
        let conn = self.acquire_connection(gfd, socket, local_addr, peer_addr);
        self.connections.insert(conn);
        self.handle.conn_count.fetch_add(1, Ordering::Relaxed);

        let action = {
            let conn = self.connections.get_mut(key).unwrap();
            self.handler.on_open(conn)
        };

        match action {
            Action::None => {
                self.reregister(key)?;
                if let Some(tx) = ack {
                    let _ = tx.send(Ok(gfd));
                }
            }
            Action::Close => {
                self.close_connection(key, true, None)?;
                if let Some(tx) = ack {
                    let _ = tx.send(Err(io::Error::new(
                        io::ErrorKind::ConnectionAborted,
                        "connection rejected by on_open",
                    )));
                }
            }
            Action::Shutdown => {
                if let Some(tx) = ack {
                    let _ = tx.send(Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "engine shutting down",
                    )));
                }
                return Err(self.trigger_global_shutdown());
            }
        }
        Ok(())
    }

    fn close_connection(
        &mut self,
        key: usize,
        graceful: bool,
        err: Option<io::Error>,
    ) -> io::Result<()> {
        if !self.connections.contains(key) {
            return Ok(());
        }

        let shutdown_requested = {
            let conn = self.connections.get_mut(key).unwrap();
            if conn.closed {
                return Ok(());
            }
            conn.closed = true;

            if graceful {
                let _ = conn.flush();
            } else {
                conn.clear_outbound();
            }
            let action = self.handler.on_close(conn, err);
            if let Some(socket) = conn.socket.as_mut() {
                let _ = self.poll.deregister(socket);
            }
            action == Action::Shutdown
        };

        let conn = self.connections.remove(key);
        self.recycle_connection(conn);
        self.handle.conn_count.fetch_sub(1, Ordering::Relaxed);

        if shutdown_requested {
            return Err(self.trigger_global_shutdown());
        }

        Ok(())
    }

    fn read_socket(&mut self, key: usize) -> io::Result<()> {
        let status = self.process_read(key)?;

        match status {
            IoStatus::Closed(graceful, err) => {
                self.close_connection(key, graceful, err)?;
            }
            IoStatus::Yield => {
                let _ = self.trigger(Priority::High, Command::Read(key));
            }
            IoStatus::Completed => {}
            IoStatus::Shutdown => {
                return Err(self.trigger_global_shutdown());
            }
        }
        Ok(())
    }

    fn process_read(&mut self, key: usize) -> io::Result<IoStatus> {
        let conn = match self.connections.get_mut(key) {
            Some(c) => c,
            None => return Ok(IoStatus::Completed),
        };

        if conn.closed {
            return Ok(IoStatus::Completed);
        }

        let is_udp = conn.is_udp();
        let mut bytes_read = 0;
        let max_batch_size = self.options.edge_triggered_io_chunk;
        let read_buffer_cap = if is_udp {
            self.options.read_buffer_cap.max(UDP_MAX_DATAGRAM)
        } else {
            self.options.read_buffer_cap
        };

        let min_read_cap = if is_udp {
            read_buffer_cap
        } else {
            (read_buffer_cap / 4).max(4096).min(read_buffer_cap)
        };

        loop {
            if bytes_read >= max_batch_size {
                return Ok(IoStatus::Yield);
            }

            self.io_buffer.clear();
            if self.io_buffer.capacity() < min_read_cap {
                self.io_buffer.reserve(read_buffer_cap);
            }
            let avail = self.io_buffer.capacity().min(read_buffer_cap);
            unsafe { self.io_buffer.set_len(avail) };

            let read_res = {
                let Some(socket) = conn.socket.as_mut() else {
                    return Ok(IoStatus::Completed);
                };
                socket.read(&mut self.io_buffer[..avail])
            };

            match read_res {
                Ok(0) if !is_udp => return Ok(IoStatus::Closed(true, None)),
                Ok(n) => {
                    bytes_read += n;
                    let io_buffer = self.io_buffer.split_to(n);
                    self.io_buffer.clear();
                    conn.io_buffer = Some(io_buffer);
                    let action = self.handler.on_traffic(conn);

                    if let Some(io_buffer) = conn.io_buffer.take() {
                        if !io_buffer.is_empty() {
                            if let Some(in_buffer) = conn.in_buffer.as_mut() {
                                in_buffer.extend_from_slice(&io_buffer);
                            } else {
                                conn.in_buffer = Some(io_buffer);
                            }
                        }
                    }

                    match action {
                        Action::None => {}
                        Action::Close => return Ok(IoStatus::Closed(true, None)),
                        Action::Shutdown => return Ok(IoStatus::Shutdown),
                    }
                }
                Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {
                    return Ok(IoStatus::Completed);
                }
                Err(ref e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Ok(IoStatus::Closed(false, Some(e))),
            }
        }
    }

    fn write_socket(&mut self, key: usize) -> io::Result<()> {
        match self.process_write(key)? {
            IoStatus::Closed(graceful, err) => {
                self.close_connection(key, graceful, err)?;
            }
            IoStatus::Yield => {
                let _ = self.trigger(Priority::High, Command::Write(key));
            }
            IoStatus::Completed => {
                self.reregister(key)?;
            }
            IoStatus::Shutdown => {
                return Err(self.trigger_global_shutdown());
            }
        }
        Ok(())
    }

    fn process_write(&mut self, key: usize) -> io::Result<IoStatus> {
        let chunk = self.options.edge_triggered_io_chunk;
        let conn = match self.connections.get_mut(key) {
            Some(c) => c,
            None => return Ok(IoStatus::Completed),
        };

        if conn.closed || !conn.has_outbound_data() {
            return Ok(IoStatus::Completed);
        }

        let mut bytes_written = 0;
        IO_SLICES.with(|cells| {
            let mut io_slices = cells.borrow_mut();
            while conn.has_outbound_data() {
                if bytes_written >= chunk {
                    return Ok(IoStatus::Yield);
                }

                io_slices.clear();
                {
                    let out_buffer = conn.out_buffer.as_ref().unwrap();
                    for buf in out_buffer.iter().take(IO_MAX) {
                        let slice = io::IoSlice::new(buf);
                        let static_slice = unsafe {
                            std::mem::transmute::<io::IoSlice<'_>, io::IoSlice<'static>>(slice)
                        };
                        io_slices.push(static_slice);
                    }
                }

                let res = conn.socket.as_mut().unwrap().write_vectored(&io_slices);
                io_slices.clear();

                match res {
                    Ok(0) => {
                        return Ok(IoStatus::Closed(
                            false,
                            Some(io::Error::new(
                                io::ErrorKind::WriteZero,
                                "peer closed during write",
                            )),
                        ));
                    }
                    Ok(n) => {
                        bytes_written += n;
                        conn.consume_outbound(n);
                    }
                    Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {
                        return Ok(IoStatus::Completed);
                    }
                    Err(ref e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Ok(IoStatus::Closed(false, Some(e))),
                }
            }
            Ok(IoStatus::Completed)
        })
    }

    fn trigger(&self, priority: Priority, command: Command) -> io::Result<bool> {
        self.handle.trigger(priority, command)
    }

    fn shutdown(&mut self) {
        if self.shutting_down {
            return;
        }
        self.shutting_down = true;

        if let Some(mut listeners) = self.listeners.take() {
            for listener in &mut listeners {
                let _ = self.poll.deregister(listener);
            }
        }

        let keys: Vec<usize> = self.connections.iter().map(|(k, _)| k).collect();
        for key in keys {
            let _ = self.close_connection(key, true, None);
        }
    }
}
