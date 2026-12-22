use bytes::Bytes;
use crossbeam::channel::Sender;
use std::io;

use crate::connection::Connection;
use crate::gfd::Gfd;
use crate::handler::Action;
use crate::socket::Socket;
use crate::socket_addr::NetworkAddress;

pub type AsyncCallback = Box<dyn FnOnce(&mut Connection, io::Result<()>) + Send>;
pub type ExecuteCallback = Box<dyn FnOnce(&mut Connection) -> Action + Send>;
pub type RegisterAck = Sender<io::Result<Gfd>>;

pub struct RegisterData {
    pub socket: Socket,
    pub local_addr: NetworkAddress,
    pub peer_addr: NetworkAddress,
    pub ack: Option<RegisterAck>,
}

pub enum Command {
    None,
    /// Hot-path zero-copy async write (kept unboxed for minimal enum size).
    AsyncWrite(Gfd, Bytes),
    AsyncWriteCb(Box<(Gfd, Bytes, AsyncCallback)>),
    AsyncWritev(Box<(Gfd, Vec<Bytes>, Option<AsyncCallback>)>),
    Register(Box<RegisterData>),
    Close(Gfd),
    Wake(Gfd),
    WakeCb(Box<(Gfd, AsyncCallback)>),
    Execute(Box<(Gfd, ExecuteCallback)>),
    Read(usize),
    Write(usize),
    Shutdown,
}

impl Command {
    #[inline]
    pub fn register(
        socket: Socket,
        local_addr: NetworkAddress,
        peer_addr: NetworkAddress,
        ack: Option<RegisterAck>,
    ) -> Self {
        Command::Register(Box::new(RegisterData {
            socket,
            local_addr,
            peer_addr,
            ack,
        }))
    }

    #[inline]
    pub fn priority(&self) -> Priority {
        match self {
            Command::None => Priority::Low,
            Command::AsyncWrite(_, _)
            | Command::AsyncWriteCb(_)
            | Command::AsyncWritev(_)
            | Command::Wake(_)
            | Command::WakeCb(_)
            | Command::Execute(_)
            | Command::Read(_)
            | Command::Write(_)
            | Command::Shutdown => Priority::High,
            Command::Register(_) | Command::Close(_) => Priority::Low,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Priority {
    High,
    Low,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_command_size_compact() {
        assert!(
            std::mem::size_of::<Command>() <= 56,
            "Command enum grew too large: {} bytes",
            std::mem::size_of::<Command>()
        );
    }
}
