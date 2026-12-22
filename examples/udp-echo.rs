use rnet::connection::Connection;
use rnet::engine::{EngineBuilder, EngineHandler};
use rnet::handler::{Action, EventHandler};
use rnet::options::Options;

use std::sync::Arc;

struct UdpEchoHandler;

impl EventHandler for UdpEchoHandler {
    fn init(_engine: Arc<EngineHandler>, _options: Arc<Options>) -> (Self, Action) {
        (UdpEchoHandler, Action::None)
    }

    fn on_traffic(&self, conn: &mut Connection) -> Action {
        if let Some(data) = conn.next_contiguous(None) {
            let _ = conn.write_bytes(data.freeze());
        }
        Action::None
    }
}

fn main() {
    let mut options = Options::builder()
        .reuse_addr(true)
        .num_event_loop(4)
        .build();

    let addrs = vec!["udp://127.0.0.1:9009"];
    let net_addrs = options.normalize(&addrs).unwrap();

    let (mut engine, _handle) = EngineBuilder::builder()
        .address(net_addrs)
        .build::<UdpEchoHandler>(options)
        .unwrap();

    println!("UDP Echo Server running on udp://127.0.0.1:9009");
    engine.run().expect("run failed");
}
