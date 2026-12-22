use bytes::Bytes;
use rnet::client::ClientBuilder;
use rnet::connection::Connection;
use rnet::engine::{EngineBuilder, EngineHandler};
use rnet::handler::{Action, EventHandler};
use rnet::options::Options;

use std::io;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

struct EchoServer;

impl EventHandler for EchoServer {
    fn init(_engine: Arc<EngineHandler>, _options: Arc<Options>) -> (Self, Action) {
        (EchoServer, Action::None)
    }

    fn on_traffic(&self, conn: &mut Connection) -> Action {
        if let Some(data) = conn.next_contiguous(None) {
            let _ = conn.write_bytes(data.freeze());
        }
        Action::None
    }
}

struct EchoClientHandler;

impl EventHandler for EchoClientHandler {
    fn init(_engine: Arc<EngineHandler>, _options: Arc<Options>) -> (Self, Action) {
        (EchoClientHandler, Action::None)
    }

    fn on_open(&self, conn: &mut Connection) -> Action {
        println!("Client connected to {}", conn.peer_addr());
        Action::None
    }

    fn on_traffic(&self, conn: &mut Connection) -> Action {
        if let Some(data) = conn.next_contiguous(None) {
            println!("Client received echo: {}", String::from_utf8_lossy(&data));
        }
        Action::None
    }

    fn on_close(&self, conn: &mut Connection, err: Option<io::Error>) -> Action {
        println!("Client closed {}: {:?}", conn.peer_addr(), err);
        Action::None
    }
}

fn main() {
    let mut server_opts = Options::builder()
        .reuse_addr(true)
        .num_event_loop(2)
        .build();
    let addrs = server_opts.normalize(&["tcp://127.0.0.1:0"]).unwrap();
    let (mut engine, server_handle) = EngineBuilder::builder()
        .address(addrs)
        .build::<EchoServer>(server_opts)
        .unwrap();

    let server_thread = thread::spawn(move || {
        engine.run().unwrap();
    });
    server_handle.wait_ready();
    let server_addr = server_handle.local_addrs()[0].to_string();
    println!("Server listening on {}", server_addr);

    let client_opts = Options::builder().num_event_loop(2).build();
    let mut client = ClientBuilder::new()
        .build::<EchoClientHandler>(client_opts)
        .unwrap();
    client.start().unwrap();

    let gfd = client.dial(&server_addr).unwrap();
    client
        .handler()
        .async_write(gfd, Bytes::from_static(b"hello from rnet client!"))
        .unwrap();

    thread::sleep(Duration::from_millis(200));

    client.stop();
    server_handle.shutdown();
    server_thread.join().unwrap();
}
