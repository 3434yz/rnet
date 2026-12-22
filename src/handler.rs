use crate::connection::Connection;
use crate::engine::EngineHandler;
use crate::options::Options;
use slab::Slab;
use std::io;
use std::sync::Arc;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    None,
    Close,
    Shutdown,
}

pub struct TickContext<'a> {
    pub(crate) loop_id: u8,
    pub(crate) engine: &'a Arc<EngineHandler>,
    pub(crate) connections: &'a mut Slab<Connection>,
}

impl<'a> TickContext<'a> {
    pub fn loop_id(&self) -> u8 {
        self.loop_id
    }

    pub fn engine(&self) -> &Arc<EngineHandler> {
        self.engine
    }

    pub fn len(&self) -> usize {
        self.connections.len()
    }

    pub fn is_empty(&self) -> bool {
        self.connections.is_empty()
    }

    pub fn connections(&mut self) -> impl Iterator<Item = &mut Connection> {
        self.connections.iter_mut().map(|(_, c)| c)
    }
}

pub trait EventHandler: Send + Sync + 'static {
    fn init(engine: Arc<EngineHandler>, options: Arc<Options>) -> (Self, Action)
    where
        Self: Sized;

    fn on_open(&self, _conn: &mut Connection) -> Action {
        Action::None
    }

    fn on_traffic(&self, _conn: &mut Connection) -> Action {
        Action::None
    }

    fn on_close(&self, _conn: &mut Connection, _err: Option<io::Error>) -> Action {
        Action::None
    }

    fn on_tick(&self, _ctx: &mut TickContext) -> (Duration, Action) {
        (Duration::from_secs(0), Action::None)
    }

    fn on_shutdown(&self) {}
}
