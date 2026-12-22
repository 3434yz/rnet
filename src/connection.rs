use crate::codec::Codec;
use crate::command::Command;
use crate::event_loop::EventLoopHandle;
use crate::gfd::Gfd;
use crate::options::Options;
use crate::socket::Socket;
use crate::socket_addr::{NetworkAddress, Protocol};

use bytes::{Buf, Bytes, BytesMut};
use smallvec::SmallVec;

use std::any::Any;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::net::SocketAddr;
use std::ops::Deref;
use std::sync::Arc;

pub enum PeekData<'a> {
    Raw(&'a [u8]),
    BytesMut(BytesMut),
}

impl Deref for PeekData<'_> {
    type Target = [u8];
    fn deref(&self) -> &Self::Target {
        match self {
            PeekData::Raw(data) => *data,
            PeekData::BytesMut(data) => &data[..],
        }
    }
}

const IO_MAX: usize = 1024;

thread_local! {
    static IO_SLICES: RefCell<Vec<std::io::IoSlice<'static>>> = RefCell::new(Vec::with_capacity(IO_MAX));
}

pub struct Connection {
    pub(crate) gfd: Gfd,
    pub(crate) socket: Option<Socket>,
    pub(crate) local_addr: NetworkAddress,
    pub(crate) peer_addr: NetworkAddress,
    pub(crate) closed: bool,
    pub(crate) write_enabled: bool,
    pub(crate) io_buffer: Option<BytesMut>,
    pub(crate) in_buffer: Option<BytesMut>,
    pub(crate) out_buffer: Option<VecDeque<Bytes>>,
    pub(crate) out_buffer_len: usize,
    pub(crate) handle: Arc<EventLoopHandle>,
    pub(crate) options: Arc<Options>,
    pub codec: Option<Box<dyn Codec>>,
    context: Option<Box<dyn Any + Send>>,
}

impl Connection {
    pub fn new(
        gfd: Gfd,
        socket: Socket,
        options: Arc<Options>,
        local_addr: NetworkAddress,
        peer_addr: NetworkAddress,
        handle: Arc<EventLoopHandle>,
    ) -> Self {
        Self {
            gfd,
            socket: Some(socket),
            local_addr,
            peer_addr,
            closed: false,
            write_enabled: false,
            in_buffer: None,
            io_buffer: None,
            out_buffer: None,
            out_buffer_len: 0,
            handle,
            options,
            codec: None,
            context: None,
        }
    }

    pub fn reset(
        &mut self,
        gfd: Gfd,
        socket: Socket,
        options: Arc<Options>,
        local_addr: NetworkAddress,
        peer_addr: NetworkAddress,
        handle: Arc<EventLoopHandle>,
    ) {
        self.gfd = gfd;
        self.socket = Some(socket);
        self.local_addr = local_addr;
        self.peer_addr = peer_addr;
        self.closed = false;
        self.write_enabled = false;
        self.handle = handle;
        self.codec = None;
        self.context = None;
        self.out_buffer_len = 0;

        if let Some(buf) = self.in_buffer.as_mut() {
            if buf.capacity() > options.read_buffer_cap {
                self.in_buffer = None;
            } else {
                buf.clear();
            }
        }
        self.io_buffer = None;
        if let Some(buf) = self.out_buffer.as_mut() {
            buf.clear();
            if buf.capacity() > 64 {
                self.out_buffer = None;
            }
        }
        self.options = options;
    }

    #[inline]
    pub fn gfd(&self) -> Gfd {
        self.gfd
    }

    #[inline]
    pub fn local_addr(&self) -> &NetworkAddress {
        &self.local_addr
    }

    #[inline]
    pub fn peer_addr(&self) -> &NetworkAddress {
        &self.peer_addr
    }

    #[inline]
    pub fn protocol(&self) -> Protocol {
        self.local_addr.protocol()
    }

    #[inline]
    pub fn is_udp(&self) -> bool {
        self.socket.as_ref().is_some_and(Socket::is_udp)
    }

    #[inline]
    pub fn is_closed(&self) -> bool {
        self.closed
    }

    /// Total number of unread inbound bytes buffered in this connection.
    #[inline]
    pub fn inbound_buffered(&self) -> usize {
        self.in_buf_len() + self.io_buf_len()
    }

    /// Total number of pending outbound bytes queued for async flushing.
    #[inline]
    pub fn outbound_buffered(&self) -> usize {
        self.out_buffer_len
    }

    /// Attach arbitrary per-connection state (corresponding to gnet's `Conn.SetContext`).
    pub fn set_context<T: Any + Send + 'static>(&mut self, ctx: T) {
        self.context = Some(Box::new(ctx));
    }

    /// Retrieve an immutable reference to the per-connection state if it matches type `T`.
    pub fn context<T: Any + 'static>(&self) -> Option<&T> {
        self.context.as_deref().and_then(|c| c.downcast_ref::<T>())
    }

    /// Retrieve a mutable reference to the per-connection state if it matches type `T`.
    pub fn context_mut<T: Any + 'static>(&mut self) -> Option<&mut T> {
        self.context
            .as_deref_mut()
            .and_then(|c| c.downcast_mut::<T>())
    }

    /// Remove and return the per-connection state if it matches type `T`.
    pub fn take_context<T: Any + 'static>(&mut self) -> Option<T> {
        let matches = self
            .context
            .as_deref()
            .is_some_and(|c| c.is::<T>());
        if matches {
            self.context
                .take()
                .and_then(|b| b.downcast::<T>().ok())
                .map(|b| *b)
        } else {
            None
        }
    }

    pub fn clear_context(&mut self) {
        self.context = None;
    }

    pub(crate) fn in_buf_len(&self) -> usize {
        match self.in_buffer {
            Some(ref buf) => buf.len(),
            None => 0,
        }
    }

    pub(crate) fn io_buf_len(&self) -> usize {
        match self.io_buffer {
            Some(ref buf) => buf.remaining(),
            None => 0,
        }
    }

    pub(crate) fn has_outbound_data(&self) -> bool {
        self.out_buffer_len > 0
    }

    pub(crate) fn push_outbound(&mut self, buf: Bytes) {
        if buf.is_empty() {
            return;
        }
        self.out_buffer_len += buf.len();
        self.out_buffer
            .get_or_insert_with(VecDeque::new)
            .push_back(buf);
    }

    pub(crate) fn clear_outbound(&mut self) {
        self.out_buffer = None;
        self.out_buffer_len = 0;
    }

    pub(crate) fn consume_outbound(&mut self, mut written: usize) {
        let Some(out_buffer) = self.out_buffer.as_mut() else {
            return;
        };
        while written > 0 {
            if let Some(front) = out_buffer.front_mut() {
                if front.len() <= written {
                    let flen = front.len();
                    written -= flen;
                    self.out_buffer_len = self.out_buffer_len.saturating_sub(flen);
                    out_buffer.pop_front();
                } else {
                    front.advance(written);
                    self.out_buffer_len = self.out_buffer_len.saturating_sub(written);
                    written = 0;
                }
            } else {
                break;
            }
        }
    }

    fn check_outbound_limit(&self, incoming_len: usize) -> io::Result<()> {
        if let Some(limit) = self.options.max_write_buffer_size {
            if self.out_buffer_len.saturating_add(incoming_len) > limit {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    format!(
                        "outbound buffer limit exceeded ({} + {} > {})",
                        self.out_buffer_len, incoming_len, limit
                    ),
                ));
            }
        }
        Ok(())
    }

    pub fn next_contiguous(&mut self, n: Option<usize>) -> Option<BytesMut> {
        let in_buffer_len = self.in_buf_len();
        let io_buffer_len = self.io_buf_len();
        let total_len = in_buffer_len + io_buffer_len;

        if total_len == 0 {
            return None;
        }

        let actual_len = match n {
            Some(0) => return None,
            Some(n) if n > total_len => return None,
            Some(n) => n,
            None => total_len,
        };

        if in_buffer_len == 0 {
            if let Some(io_buffer_mut) = self.io_buffer.as_mut() {
                let data = io_buffer_mut.split_to(actual_len);
                return Some(data);
            }
            return None;
        }

        let remaining = actual_len;
        let Some(in_buf_mut) = self.in_buffer.as_mut() else {
            return None;
        };

        if remaining <= in_buffer_len {
            let data = in_buf_mut.split_to(actual_len);
            if in_buf_mut.is_empty() {
                self.in_buffer = None;
            }
            return Some(data);
        }

        let io_buffer_mut = self.io_buffer.as_mut().unwrap();
        let copy_by_io = remaining - in_buffer_len;
        let mut in_buffer = self.in_buffer.take().unwrap();
        in_buffer.extend_from_slice(&io_buffer_mut[..copy_by_io]);
        io_buffer_mut.advance(copy_by_io);
        Some(in_buffer)
    }

    pub fn next_vectored(&mut self, n: Option<usize>) -> Option<SmallVec<[BytesMut; 2]>> {
        let in_buffer_len = self.in_buf_len();
        let io_buffer_len = self.io_buf_len();
        let total_len = in_buffer_len + io_buffer_len;

        if total_len == 0 {
            return None;
        }

        let actual_len = match n {
            Some(0) => return None,
            Some(n) if n > total_len => return None,
            Some(n) => n,
            None => total_len,
        };

        let mut remaining = actual_len;
        let mut result = SmallVec::new();

        if let Some(in_buf_mut) = self.in_buffer.as_mut() {
            let len = std::cmp::min(remaining, in_buf_mut.len());
            if len > 0 {
                let data = in_buf_mut.split_to(len);
                result.push(data);
                remaining -= len;
            }
            if in_buf_mut.is_empty() {
                self.in_buffer = None;
            }
        }

        if remaining > 0 {
            if let Some(io_buf_mut) = self.io_buffer.as_mut() {
                let data = io_buf_mut.split_to(remaining);
                result.push(data);
            }
        }

        Some(result)
    }

    pub fn peek(&self, n: Option<usize>) -> Option<PeekData<'_>> {
        let in_buffer_len = self.in_buf_len();
        let io_buffer_len = self.io_buf_len();
        let total_len = in_buffer_len + io_buffer_len;

        if total_len == 0 {
            return None;
        }

        let actual_len = match n {
            Some(0) => return None,
            Some(n) if n > total_len => return None,
            Some(n) => n,
            None => total_len,
        };

        if in_buffer_len == 0 {
            if let Some(io_buffer_ref) = self.io_buffer.as_ref() {
                return Some(PeekData::Raw(&io_buffer_ref[..actual_len]));
            }
            return None;
        }

        let remaining = actual_len;
        let Some(in_buf_ref) = self.in_buffer.as_ref() else {
            return None;
        };

        if remaining <= in_buffer_len {
            return Some(PeekData::Raw(&in_buf_ref[..actual_len]));
        }

        let copy_by_io = remaining - in_buffer_len;
        let io_buffer_ref = self.io_buffer.as_ref().unwrap();
        let mut data = BytesMut::with_capacity(actual_len);
        data.extend_from_slice(in_buf_ref);
        data.extend_from_slice(&io_buffer_ref[..copy_by_io]);
        Some(PeekData::BytesMut(data))
    }

    pub fn discard(&mut self, n: Option<usize>) -> Option<usize> {
        let in_buffer_len = self.in_buf_len();
        let io_buffer_len = self.io_buf_len();
        let total_len = in_buffer_len + io_buffer_len;

        if total_len == 0 {
            return None;
        }

        let actual_len = match n {
            Some(0) => return Some(0),
            Some(n) if n > total_len => return None,
            Some(n) => n,
            None => total_len,
        };

        if in_buffer_len == 0 {
            if let Some(io_buffer_mut) = self.io_buffer.as_mut() {
                io_buffer_mut.advance(actual_len);
                return Some(actual_len);
            }
            return None;
        }

        let remaining = actual_len;
        let in_buf_mut = self.in_buffer.as_mut().unwrap();

        if remaining <= in_buffer_len {
            in_buf_mut.advance(remaining);
            if in_buf_mut.is_empty() {
                self.in_buffer = None;
            }
            return Some(actual_len);
        }

        self.in_buffer = None;
        let discard_from_io = remaining - in_buffer_len;
        let io_buffer_mut = self.io_buffer.as_mut().unwrap();
        io_buffer_mut.advance(discard_from_io);
        Some(actual_len)
    }

    pub fn set_codec<C: Codec + 'static>(&mut self, codec: C) {
        self.codec = Some(Box::new(codec));
    }

    /// Decode the next framed message from the combined inbound buffers (`in_buffer` + `io_buffer`).
    pub fn next_message(&mut self) -> io::Result<Option<Box<dyn Any + Send>>> {
        let Some(mut codec) = self.codec.take() else {
            return Ok(None);
        };

        let result = if let Some(in_buf) = self.in_buffer.as_mut() {
            if let Some(mut io_buf) = self.io_buffer.take() {
                if !io_buf.is_empty() {
                    in_buf.extend_from_slice(&io_buf);
                    io_buf.clear();
                }
            }
            let res = codec.decode(in_buf);
            if in_buf.is_empty() {
                self.in_buffer = None;
            }
            res
        } else if let Some(io_buf) = self.io_buffer.as_mut() {
            if io_buf.is_empty() {
                Ok(None)
            } else {
                codec.decode(io_buf)
            }
        } else {
            Ok(None)
        };

        self.codec = Some(codec);
        result
    }

    /// Convenience helper that decodes the next message and downcasts it to `T`.
    pub fn next_message_as<T: 'static>(&mut self) -> io::Result<Option<T>> {
        match self.next_message()? {
            Some(boxed) => match boxed.downcast::<T>() {
                Ok(v) => Ok(Some(*v)),
                Err(_) => Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "decoded message type mismatch",
                )),
            },
            None => Ok(None),
        }
    }

    pub fn send<T: 'static + Send>(&mut self, msg: T) -> io::Result<()> {
        let Some(mut codec) = self.codec.take() else {
            return Err(io::Error::new(io::ErrorKind::Other, "No codec set"));
        };
        let mut buf = BytesMut::new();
        let encode_res = codec.encode(Box::new(msg), &mut buf);
        self.codec = Some(codec);
        encode_res?;
        let bytes = buf.freeze();
        self.write_bytes(bytes)?;
        Ok(())
    }

    /// Send a UDP datagram to an explicit destination address.
    pub fn send_to(&self, buf: &[u8], addr: SocketAddr) -> io::Result<usize> {
        let socket = self
            .socket
            .as_ref()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "socket closed"))?;
        socket.send_to(buf, addr)
    }

    /// Enable or disable `TCP_NODELAY` on this connection (no-op for non-TCP sockets).
    pub fn set_nodelay(&self, nodelay: bool) -> io::Result<()> {
        let socket = self
            .socket
            .as_ref()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "socket closed"))?;
        socket.set_nodelay(nodelay)
    }

    pub fn write_bytes(&mut self, buf: Bytes) -> io::Result<usize> {
        let len = buf.len();
        if len == 0 {
            return Ok(0);
        }

        if matches!(self.socket, Some(Socket::UdpResponder { .. })) {
            return self.socket.as_mut().unwrap().write(&buf);
        }

        if self.has_outbound_data() {
            self.check_outbound_limit(len)?;
            self.push_outbound(buf);
            return Ok(len);
        }

        let Some(socket) = self.socket.as_mut() else {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "connection closed",
            ));
        };

        match socket.write(&buf) {
            Ok(n) => {
                if n < len {
                    let remaining = buf.slice(n..);
                    self.check_outbound_limit(remaining.len())?;
                    self.push_outbound(remaining);
                }
                Ok(len)
            }
            Err(ref e)
                if e.kind() == io::ErrorKind::WouldBlock
                    || e.kind() == io::ErrorKind::Interrupted =>
            {
                self.check_outbound_limit(len)?;
                self.push_outbound(buf);
                Ok(len)
            }
            Err(e) => Err(e),
        }
    }

    pub fn write_vectored_bytes(&mut self, bufs: &[Bytes]) -> io::Result<usize> {
        let total_len: usize = bufs.iter().map(|b| b.len()).sum();
        if total_len == 0 {
            return Ok(0);
        }

        if matches!(self.socket, Some(Socket::UdpResponder { .. })) {
            return IO_SLICES.with(|cells| {
                let mut io_slices = cells.borrow_mut();
                io_slices.clear();
                for buf in bufs {
                    let slice = io::IoSlice::new(buf);
                    let static_slice = unsafe {
                        std::mem::transmute::<io::IoSlice<'_>, io::IoSlice<'static>>(slice)
                    };
                    io_slices.push(static_slice);
                }
                let res = self.socket.as_mut().unwrap().write_vectored(&io_slices);
                io_slices.clear();
                res
            });
        }

        if self.has_outbound_data() {
            self.check_outbound_limit(total_len)?;
            for buf in bufs {
                self.push_outbound(buf.clone());
            }
            return Ok(total_len);
        }

        if self.socket.is_none() {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "connection closed",
            ));
        }

        let res = IO_SLICES.with(|cells| {
            let mut io_slices = cells.borrow_mut();
            io_slices.clear();
            for buf in bufs {
                let slice = io::IoSlice::new(buf);
                let static_slice = unsafe {
                    std::mem::transmute::<io::IoSlice<'_>, io::IoSlice<'static>>(slice)
                };
                io_slices.push(static_slice);
            }
            let r = self.socket.as_mut().unwrap().write_vectored(&io_slices);
            io_slices.clear();
            r
        });

        match res {
            Ok(n) => {
                if n < total_len {
                    let remaining_total = total_len - n;
                    self.check_outbound_limit(remaining_total)?;
                    let mut written = n;
                    for buf in bufs {
                        let len = buf.len();
                        if written >= len {
                            written -= len;
                        } else if written > 0 {
                            self.push_outbound(buf.slice(written..));
                            written = 0;
                        } else {
                            self.push_outbound(buf.clone());
                        }
                    }
                }
                Ok(total_len)
            }
            Err(ref e)
                if e.kind() == io::ErrorKind::WouldBlock
                    || e.kind() == io::ErrorKind::Interrupted =>
            {
                self.check_outbound_limit(total_len)?;
                for buf in bufs {
                    self.push_outbound(buf.clone());
                }
                Ok(total_len)
            }
            Err(e) => Err(e),
        }
    }

    /// Schedule an asynchronous close of this connection (safe against Gfd/slab reuse).
    pub fn close(&mut self) {
        if self.closed {
            return;
        }
        let cmd = Command::Close(self.gfd);
        let _ = self.handle.trigger(cmd.priority(), cmd);
    }

    /// Wake this connection on its owning EventLoop, triggering `EventHandler::on_traffic`.
    pub fn wake(&self) {
        if self.closed {
            return;
        }
        let cmd = Command::Wake(self.gfd);
        let _ = self.handle.trigger(cmd.priority(), cmd);
    }
}

impl Read for Connection {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let mut total_read = 0;

        if let Some(in_buf) = self.in_buffer.as_mut() {
            let len = std::cmp::min(buf.len(), in_buf.len());
            if len > 0 {
                buf[..len].copy_from_slice(&in_buf[..len]);
                in_buf.advance(len);
                total_read += len;
            }
            if in_buf.is_empty() {
                self.in_buffer = None;
            }
        }

        if total_read == buf.len() {
            return Ok(total_read);
        }

        if let Some(io_buf) = self.io_buffer.as_mut() {
            let remaining = buf.len() - total_read;
            let len = std::cmp::min(remaining, io_buf.len());
            if len > 0 {
                buf[total_read..total_read + len].copy_from_slice(&io_buf[..len]);
                io_buf.advance(len);
                total_read += len;
            }
        }

        Ok(total_read)
    }
}

impl Write for Connection {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }

        if matches!(self.socket, Some(Socket::UdpResponder { .. })) {
            return self.socket.as_mut().unwrap().write(buf);
        }

        if self.has_outbound_data() {
            self.check_outbound_limit(buf.len())?;
            self.push_outbound(Bytes::copy_from_slice(buf));
            return Ok(buf.len());
        }

        let Some(socket) = self.socket.as_mut() else {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "connection closed",
            ));
        };

        match socket.write(buf) {
            Ok(n) => {
                if n < buf.len() {
                    let remaining = Bytes::copy_from_slice(&buf[n..]);
                    self.check_outbound_limit(remaining.len())?;
                    self.push_outbound(remaining);
                }
                Ok(buf.len())
            }
            Err(ref e)
                if e.kind() == io::ErrorKind::WouldBlock
                    || e.kind() == io::ErrorKind::Interrupted =>
            {
                self.check_outbound_limit(buf.len())?;
                self.push_outbound(Bytes::copy_from_slice(buf));
                Ok(buf.len())
            }
            Err(e) => Err(e),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.socket.is_none() {
            return Ok(());
        }

        if !self.has_outbound_data() {
            return self.socket.as_mut().unwrap().flush();
        }

        IO_SLICES.with(|cells| {
            let mut io_slices = cells.borrow_mut();
            while self.has_outbound_data() {
                io_slices.clear();
                {
                    let out_buffer = self.out_buffer.as_ref().unwrap();
                    for buf in out_buffer.iter().take(IO_MAX) {
                        let slice = io::IoSlice::new(buf);
                        let static_slice = unsafe {
                            std::mem::transmute::<io::IoSlice<'_>, io::IoSlice<'static>>(slice)
                        };
                        io_slices.push(static_slice);
                    }
                }

                let res = self.socket.as_mut().unwrap().write_vectored(&io_slices);
                io_slices.clear();

                match res {
                    Ok(0) => {
                        return Err(io::Error::new(
                            io::ErrorKind::WriteZero,
                            "connection closed",
                        ));
                    }
                    Ok(n) => {
                        self.consume_outbound(n);
                    }
                    Err(ref e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {
                        return Err(io::Error::new(
                            io::ErrorKind::WouldBlock,
                            "flush would block",
                        ));
                    }
                    Err(e) => return Err(e),
                }
            }
            Ok(())
        })?;
        self.socket.as_mut().unwrap().flush()
    }

    fn write_vectored(&mut self, bufs: &[io::IoSlice<'_>]) -> io::Result<usize> {
        let total_len: usize = bufs.iter().map(|b| b.len()).sum();
        if total_len == 0 {
            return Ok(0);
        }

        if matches!(self.socket, Some(Socket::UdpResponder { .. })) {
            return self.socket.as_mut().unwrap().write_vectored(bufs);
        }

        if self.has_outbound_data() {
            self.check_outbound_limit(total_len)?;
            for buf in bufs {
                self.push_outbound(Bytes::copy_from_slice(buf));
            }
            return Ok(total_len);
        }

        let Some(socket) = self.socket.as_mut() else {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "connection closed",
            ));
        };

        match socket.write_vectored(bufs) {
            Ok(n) => {
                if n < total_len {
                    self.check_outbound_limit(total_len - n)?;
                    let mut written = n;
                    for buf in bufs {
                        let len = buf.len();
                        if written >= len {
                            written -= len;
                        } else {
                            self.push_outbound(Bytes::copy_from_slice(&buf[written..]));
                            written = 0;
                        }
                    }
                }
                Ok(total_len)
            }
            Err(ref e)
                if e.kind() == io::ErrorKind::WouldBlock
                    || e.kind() == io::ErrorKind::Interrupted =>
            {
                self.check_outbound_limit(total_len)?;
                for buf in bufs {
                    self.push_outbound(Bytes::copy_from_slice(buf));
                }
                Ok(total_len)
            }
            Err(e) => Err(e),
        }
    }
}
