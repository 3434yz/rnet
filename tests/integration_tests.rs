use bytes::{BufMut, Bytes, BytesMut};
use rnet::balancer::{Balancer, LoadBalancer};
use rnet::client::ClientBuilder;
use rnet::codec::{DelimiterCodec, LengthFieldBasedFrameCodec};
use rnet::connection::Connection;
use rnet::engine::{EngineBuilder, EngineHandler};
use rnet::event_loop::EventLoopHandle;
use rnet::gfd::Gfd;
use rnet::handler::{Action, EventHandler, TickContext};
use rnet::options::{Level, LoadBalancing, Options};
use rnet::socket_addr::NetworkAddress;

use std::io::{self, Read, Write};
use std::net::{TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

#[test]
fn test_tcp_echo_and_connection_context() {
    struct CtxHandler {
        open_count: Arc<AtomicUsize>,
        close_count: Arc<AtomicUsize>,
    }

    static OPEN: AtomicUsize = AtomicUsize::new(0);
    static CLOSE: AtomicUsize = AtomicUsize::new(0);

    impl EventHandler for CtxHandler {
        fn init(_engine: Arc<EngineHandler>, _options: Arc<Options>) -> (Self, Action) {
            OPEN.store(0, Ordering::SeqCst);
            CLOSE.store(0, Ordering::SeqCst);
            (
                Self {
                    open_count: Arc::new(AtomicUsize::new(0)),
                    close_count: Arc::new(AtomicUsize::new(0)),
                },
                Action::None,
            )
        }

        fn on_open(&self, conn: &mut Connection) -> Action {
            conn.set_context(0usize);
            self.open_count.fetch_add(1, Ordering::SeqCst);
            OPEN.fetch_add(1, Ordering::SeqCst);
            Action::None
        }

        fn on_traffic(&self, conn: &mut Connection) -> Action {
            if let Some(data) = conn.next_contiguous(None) {
                let count = conn.context_mut::<usize>().unwrap();
                *count += 1;
                let reply = format!("{}:{}", *count, String::from_utf8_lossy(&data));
                let _ = conn.write_bytes(Bytes::from(reply));
            }
            Action::None
        }

        fn on_close(&self, conn: &mut Connection, _err: Option<io::Error>) -> Action {
            let final_count = conn.take_context::<usize>().unwrap_or(0);
            assert!(final_count >= 2);
            self.close_count.fetch_add(1, Ordering::SeqCst);
            CLOSE.fetch_add(1, Ordering::SeqCst);
            Action::None
        }
    }

    let mut opts = Options::builder()
        .reuse_addr(true)
        .num_event_loop(2)
        .build();
    let addrs = opts.normalize(&["tcp://127.0.0.1:0"]).unwrap();
    let (mut engine, handle) = EngineBuilder::builder()
        .address(addrs)
        .build::<CtxHandler>(opts)
        .unwrap();

    let t = thread::spawn(move || engine.run().unwrap());
    assert!(handle.wait_ready_timeout(Duration::from_secs(3)));
    let addr = handle.local_addrs()[0].as_socket_addr().unwrap();

    let mut stream = TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();

    stream.write_all(b"hi").unwrap();
    let mut buf = [0u8; 4];
    stream.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"1:hi");
    assert_eq!(handle.count_connections(), 1);

    stream.write_all(b"ok").unwrap();
    stream.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"2:ok");

    drop(stream);
    // Wait briefly for close event
    for _ in 0..50 {
        if handle.count_connections() == 0 && CLOSE.load(Ordering::SeqCst) == 1 {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(handle.count_connections(), 0);
    assert_eq!(OPEN.load(Ordering::SeqCst), 1);
    assert_eq!(CLOSE.load(Ordering::SeqCst), 1);

    handle.shutdown();
    t.join().unwrap();
}

#[test]
fn test_codec_first_packet_and_fragmentation() {
    struct FramedHandler;

    impl EventHandler for FramedHandler {
        fn init(_engine: Arc<EngineHandler>, _options: Arc<Options>) -> (Self, Action) {
            (FramedHandler, Action::None)
        }

        fn on_open(&self, conn: &mut Connection) -> Action {
            conn.set_codec(LengthFieldBasedFrameCodec::u32_be(1024));
            Action::None
        }

        fn on_traffic(&self, conn: &mut Connection) -> Action {
            while let Ok(Some(frame)) = conn.next_message_as::<BytesMut>() {
                let _ = conn.send(frame.freeze());
            }
            Action::None
        }
    }

    let mut opts = Options::builder()
        .reuse_addr(true)
        .num_event_loop(2)
        .build();
    let addrs = opts.normalize(&["tcp://127.0.0.1:0"]).unwrap();
    let (mut engine, handle) = EngineBuilder::builder()
        .address(addrs)
        .build::<FramedHandler>(opts)
        .unwrap();

    let t = thread::spawn(move || engine.run().unwrap());
    assert!(handle.wait_ready_timeout(Duration::from_secs(3)));
    let addr = handle.local_addrs()[0].as_socket_addr().unwrap();

    let mut stream = TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();

    // Send a single complete frame as the VERY FIRST packet — must decode immediately!
    let mut pkt = BytesMut::new();
    pkt.put_u32(5);
    pkt.extend_from_slice(b"first");
    stream.write_all(&pkt).unwrap();

    let mut resp = [0u8; 9];
    stream.read_exact(&mut resp).unwrap();
    assert_eq!(&resp[..4], &5u32.to_be_bytes());
    assert_eq!(&resp[4..], b"first");

    // Send a fragmented frame across two writes
    let mut frag = BytesMut::new();
    frag.put_u32(6);
    frag.extend_from_slice(b"split!");
    stream.write_all(&frag[..5]).unwrap();
    thread::sleep(Duration::from_millis(20));
    stream.write_all(&frag[5..]).unwrap();

    let mut resp2 = [0u8; 10];
    stream.read_exact(&mut resp2).unwrap();
    assert_eq!(&resp2[..4], &6u32.to_be_bytes());
    assert_eq!(&resp2[4..], b"split!");

    drop(stream);
    handle.shutdown();
    t.join().unwrap();
}

#[test]
fn test_async_write_writev_callback_wake_execute() {
    static LAST_GFD: Mutex<Option<Gfd>> = Mutex::new(None);
    static WAKE_TRIGGERED: AtomicBool = AtomicBool::new(false);
    static CB_CALLED: AtomicBool = AtomicBool::new(false);

    struct AsyncApiHandler;

    impl EventHandler for AsyncApiHandler {
        fn init(_engine: Arc<EngineHandler>, _options: Arc<Options>) -> (Self, Action) {
            *LAST_GFD.lock().unwrap() = None;
            WAKE_TRIGGERED.store(false, Ordering::SeqCst);
            CB_CALLED.store(false, Ordering::SeqCst);
            (AsyncApiHandler, Action::None)
        }

        fn on_open(&self, conn: &mut Connection) -> Action {
            conn.set_context(String::from("init"));
            *LAST_GFD.lock().unwrap() = Some(conn.gfd());
            Action::None
        }

        fn on_traffic(&self, conn: &mut Connection) -> Action {
            if conn.inbound_buffered() == 0 {
                // Triggered by wake()!
                WAKE_TRIGGERED.store(true, Ordering::SeqCst);
                let _ = conn.write_bytes(Bytes::from_static(b"WOKEN\n"));
            }
            Action::None
        }
    }

    let mut opts = Options::builder()
        .reuse_addr(true)
        .num_event_loop(2)
        .build();
    let addrs = opts.normalize(&["tcp://127.0.0.1:0"]).unwrap();
    let (mut engine, handle) = EngineBuilder::builder()
        .address(addrs)
        .build::<AsyncApiHandler>(opts)
        .unwrap();

    let t = thread::spawn(move || engine.run().unwrap());
    assert!(handle.wait_ready_timeout(Duration::from_secs(3)));
    let addr = handle.local_addrs()[0].as_socket_addr().unwrap();

    let mut stream = TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();

    // Wait for on_open to record Gfd
    let mut gfd = None;
    for _ in 0..50 {
        if let Some(g) = *LAST_GFD.lock().unwrap() {
            gfd = Some(g);
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    let gfd = gfd.expect("gfd should be recorded in on_open");

    // 1. async_write_with_callback
    handle
        .async_write_with_callback(gfd, Bytes::from_static(b"A"), |_conn, res| {
            assert!(res.is_ok());
            CB_CALLED.store(true, Ordering::SeqCst);
        })
        .unwrap();

    // 2. async_writev
    handle
        .async_writev(gfd, vec![Bytes::from_static(b"B"), Bytes::from_static(b"C")])
        .unwrap();

    // 3. execute on connection's EventLoop
    handle
        .execute(gfd, |conn| {
            let msg = {
                let tag = conn.context_mut::<String>().unwrap();
                *tag = String::from("exec");
                format!("{}!", tag)
            };
            let _ = conn.write_bytes(Bytes::from(msg));
            Action::None
        })
        .unwrap();

    // 4. wake
    handle.wake(gfd).unwrap();

    let mut expected = [0u8; 14]; // "A" + "BC" + "exec!" + "WOKEN\n"
    stream.read_exact(&mut expected).unwrap();
    assert_eq!(&expected, b"ABCexec!WOKEN\n");
    assert!(CB_CALLED.load(Ordering::SeqCst));
    assert!(WAKE_TRIGGERED.load(Ordering::SeqCst));

    // 5. async_close
    handle.async_close(gfd).unwrap();
    let mut eof_buf = [0u8; 4];
    let n = stream.read(&mut eof_buf).unwrap();
    assert_eq!(n, 0);

    handle.shutdown();
    t.join().unwrap();
}

#[test]
fn test_on_open_reject_and_banner() {
    static NEXT_REJECT: AtomicBool = AtomicBool::new(true);
    static CLOSED_COUNT: AtomicUsize = AtomicUsize::new(0);

    struct GatekeeperHandler;

    impl EventHandler for GatekeeperHandler {
        fn init(_engine: Arc<EngineHandler>, _options: Arc<Options>) -> (Self, Action) {
            NEXT_REJECT.store(true, Ordering::SeqCst);
            CLOSED_COUNT.store(0, Ordering::SeqCst);
            (GatekeeperHandler, Action::None)
        }

        fn on_open(&self, conn: &mut Connection) -> Action {
            if NEXT_REJECT.swap(false, Ordering::SeqCst) {
                let _ = conn.write_bytes(Bytes::from_static(b"DENY"));
                Action::Close
            } else {
                let _ = conn.write_bytes(Bytes::from_static(b"WELCOME"));
                Action::None
            }
        }

        fn on_close(&self, _conn: &mut Connection, _err: Option<io::Error>) -> Action {
            CLOSED_COUNT.fetch_add(1, Ordering::SeqCst);
            Action::None
        }
    }

    let mut opts = Options::builder()
        .reuse_addr(true)
        .num_event_loop(1)
        .build();
    let addrs = opts.normalize(&["tcp://127.0.0.1:0"]).unwrap();
    let (mut engine, handle) = EngineBuilder::builder()
        .address(addrs)
        .build::<GatekeeperHandler>(opts)
        .unwrap();

    let t = thread::spawn(move || engine.run().unwrap());
    assert!(handle.wait_ready_timeout(Duration::from_secs(3)));
    let addr = handle.local_addrs()[0].as_socket_addr().unwrap();

    // First connection gets rejected by on_open (receives DENY then EOF)
    let mut s1 = TcpStream::connect(addr).unwrap();
    s1.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let mut out = Vec::new();
    s1.read_to_end(&mut out).unwrap();
    assert_eq!(out, b"DENY");
    assert_eq!(CLOSED_COUNT.load(Ordering::SeqCst), 1);
    assert_eq!(handle.count_connections(), 0);

    // Second connection gets WELCOME banner
    let mut s2 = TcpStream::connect(addr).unwrap();
    s2.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let mut buf = [0u8; 7];
    s2.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"WELCOME");
    assert_eq!(handle.count_connections(), 1);

    drop(s2);
    handle.shutdown();
    t.join().unwrap();
}

#[test]
fn test_action_shutdown_from_traffic_and_on_tick() {
    static SHUTDOWN_CALLED: AtomicUsize = AtomicUsize::new(0);

    struct ShutdownTriggerHandler;

    impl EventHandler for ShutdownTriggerHandler {
        fn init(_engine: Arc<EngineHandler>, _options: Arc<Options>) -> (Self, Action) {
            SHUTDOWN_CALLED.store(0, Ordering::SeqCst);
            (ShutdownTriggerHandler, Action::None)
        }

        fn on_traffic(&self, conn: &mut Connection) -> Action {
            if let Some(data) = conn.next_contiguous(None) {
                if &data[..] == b"QUIT" {
                    return Action::Shutdown;
                }
            }
            Action::None
        }

        fn on_tick(&self, ctx: &mut TickContext) -> (Duration, Action) {
            for conn in ctx.connections() {
                let _ = conn.write_bytes(Bytes::from_static(b"TICK"));
            }
            (Duration::from_millis(30), Action::None)
        }

        fn on_shutdown(&self) {
            SHUTDOWN_CALLED.fetch_add(1, Ordering::SeqCst);
        }
    }

    let mut opts = Options::builder()
        .reuse_addr(true)
        .num_event_loop(2)
        .ticker(true)
        .build();
    let addrs = opts.normalize(&["tcp://127.0.0.1:0"]).unwrap();
    let (mut engine, handle) = EngineBuilder::builder()
        .address(addrs)
        .build::<ShutdownTriggerHandler>(opts)
        .unwrap();

    let t = thread::spawn(move || engine.run().unwrap());
    assert!(handle.wait_ready_timeout(Duration::from_secs(3)));
    let addr = handle.local_addrs()[0].as_socket_addr().unwrap();

    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();

    // Wait for a tick heartbeat
    let mut tick_buf = [0u8; 4];
    s.read_exact(&mut tick_buf).unwrap();
    assert_eq!(&tick_buf, b"TICK");

    // Send QUIT to trigger Action::Shutdown across ALL event loops & acceptor!
    s.write_all(b"QUIT").unwrap();

    t.join().unwrap();
    assert_eq!(SHUTDOWN_CALLED.load(Ordering::SeqCst), 1);
}

#[test]
fn test_source_addr_hash_and_custom_balancer() {
    struct AlwaysLoopOne;
    impl LoadBalancer for AlwaysLoopOne {
        fn select(&self, workers: &[Arc<EventLoopHandle>], _peer: &NetworkAddress) -> usize {
            if workers.len() > 1 { 1 } else { 0 }
        }
    }

    static OBSERVED_LOOP: AtomicUsize = AtomicUsize::new(usize::MAX);

    struct LoopObserver;
    impl EventHandler for LoopObserver {
        fn init(_engine: Arc<EngineHandler>, _options: Arc<Options>) -> (Self, Action) {
            OBSERVED_LOOP.store(usize::MAX, Ordering::SeqCst);
            (LoopObserver, Action::None)
        }

        fn on_open(&self, conn: &mut Connection) -> Action {
            OBSERVED_LOOP.store(conn.gfd().event_loop_index(), Ordering::SeqCst);
            let _ = conn.write_bytes(Bytes::from(format!("{}", conn.gfd().event_loop_index())));
            Action::None
        }
    }

    // 1. Custom balancer must NOT be overwritten by Options::lb
    let mut opts = Options::builder()
        .lb(LoadBalancing::RoundRobin)
        .reuse_addr(true)
        .num_event_loop(3)
        .build();
    let addrs = opts.normalize(&["tcp://127.0.0.1:0"]).unwrap();
    let (mut engine, handle) = EngineBuilder::builder()
        .address(addrs)
        .load_balancer(Balancer::custom(AlwaysLoopOne))
        .build::<LoopObserver>(opts)
        .unwrap();

    let t = thread::spawn(move || engine.run().unwrap());
    assert!(handle.wait_ready_timeout(Duration::from_secs(3)));
    let addr = handle.local_addrs()[0].as_socket_addr().unwrap();

    for _ in 0..3 {
        let mut s = TcpStream::connect(addr).unwrap();
        let mut b = [0u8; 1];
        s.read_exact(&mut b).unwrap();
        assert_eq!(&b, b"1");
    }

    handle.shutdown();
    t.join().unwrap();

    // 2. SourceAddrHash must not panic (was todo!())
    let mut opts2 = Options::builder()
        .lb(LoadBalancing::SourceAddrHash)
        .reuse_addr(true)
        .num_event_loop(3)
        .build();
    let addrs2 = opts2.normalize(&["tcp://127.0.0.1:0"]).unwrap();
    let (mut engine2, handle2) = EngineBuilder::builder()
        .address(addrs2)
        .build::<LoopObserver>(opts2)
        .unwrap();
    let t2 = thread::spawn(move || engine2.run().unwrap());
    assert!(handle2.wait_ready_timeout(Duration::from_secs(3)));
    let addr2 = handle2.local_addrs()[0].as_socket_addr().unwrap();

    let mut s = TcpStream::connect(addr2).unwrap();
    let mut b = [0u8; 1];
    s.read_exact(&mut b).unwrap();
    assert!(b[0] >= b'0' && b[0] <= b'2');

    handle2.shutdown();
    t2.join().unwrap();
}

#[test]
fn test_udp_server_echo() {
    struct UdpEcho;

    impl EventHandler for UdpEcho {
        fn init(_engine: Arc<EngineHandler>, _options: Arc<Options>) -> (Self, Action) {
            (UdpEcho, Action::None)
        }

        fn on_traffic(&self, conn: &mut Connection) -> Action {
            assert!(conn.is_udp());
            if let Some(data) = conn.next_contiguous(None) {
                let _ = conn.write_bytes(data.freeze());
            }
            Action::None
        }
    }

    let mut opts = Options::builder()
        .reuse_addr(true)
        .num_event_loop(2)
        .build();
    let addrs = opts.normalize(&["udp://127.0.0.1:0"]).unwrap();
    assert!(opts.reuse_port);

    let (mut engine, handle) = EngineBuilder::builder()
        .address(addrs)
        .build::<UdpEcho>(opts)
        .unwrap();

    let t = thread::spawn(move || engine.run().unwrap());
    assert!(handle.wait_ready_timeout(Duration::from_secs(3)));
    let addr = handle.local_addrs()[0].as_socket_addr().unwrap();

    let client = UdpSocket::bind("127.0.0.1:0").unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();

    for i in 0..5 {
        let msg = format!("udp-dgram-{}", i);
        client.send_to(msg.as_bytes(), addr).unwrap();
        let mut buf = [0u8; 64];
        let (n, from) = client.recv_from(&mut buf).unwrap();
        assert_eq!(from, addr);
        assert_eq!(&buf[..n], msg.as_bytes());
    }

    handle.shutdown();
    t.join().unwrap();
}

#[test]
#[cfg(unix)]
fn test_unix_socket_echo_and_cleanup() {
    struct UnixEcho;

    impl EventHandler for UnixEcho {
        fn init(_engine: Arc<EngineHandler>, _options: Arc<Options>) -> (Self, Action) {
            (UnixEcho, Action::None)
        }

        fn on_traffic(&self, conn: &mut Connection) -> Action {
            if let Some(data) = conn.next_contiguous(None) {
                let _ = conn.write_bytes(data.freeze());
            }
            Action::None
        }
    }

    let sock_path = std::env::temp_dir().join(format!(
        "rnet_test_unix_{}.sock",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&sock_path);
    let url = format!("unix://{}", sock_path.display());

    let mut opts = Options::builder().num_event_loop(2).build();
    let addrs = opts.normalize(&[url]).unwrap();
    let (mut engine, handle) = EngineBuilder::builder()
        .address(addrs)
        .build::<UnixEcho>(opts)
        .unwrap();

    let t = thread::spawn(move || engine.run().unwrap());
    assert!(handle.wait_ready_timeout(Duration::from_secs(3)));

    let mut stream = std::os::unix::net::UnixStream::connect(&sock_path).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    stream.write_all(b"unix-ping").unwrap();
    let mut buf = [0u8; 9];
    stream.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"unix-ping");

    drop(stream);
    handle.shutdown();
    t.join().unwrap();

    // Listener Drop should clean up the socket file
    assert!(!sock_path.exists());
}

#[test]
fn test_client_dial_tcp_and_udp_and_line_codec() {
    struct LineEchoServer;

    impl EventHandler for LineEchoServer {
        fn init(_engine: Arc<EngineHandler>, _options: Arc<Options>) -> (Self, Action) {
            (LineEchoServer, Action::None)
        }

        fn on_open(&self, conn: &mut Connection) -> Action {
            conn.set_codec(DelimiterCodec::line(1024));
            Action::None
        }

        fn on_traffic(&self, conn: &mut Connection) -> Action {
            if conn.is_udp() {
                if let Some(d) = conn.next_contiguous(None) {
                    let _ = conn.write_bytes(d.freeze());
                }
            } else {
                while let Ok(Some(line)) = conn.next_message_as::<BytesMut>() {
                    let _ = conn.send(line.freeze());
                }
            }
            Action::None
        }
    }

    static RECEIVED: Mutex<Vec<String>> = Mutex::new(Vec::new());

    struct RecordingClient;

    impl EventHandler for RecordingClient {
        fn init(_engine: Arc<EngineHandler>, _options: Arc<Options>) -> (Self, Action) {
            RECEIVED.lock().unwrap().clear();
            (RecordingClient, Action::None)
        }

        fn on_traffic(&self, conn: &mut Connection) -> Action {
            if let Some(data) = conn.next_contiguous(None) {
                RECEIVED
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&data).to_string());
            }
            Action::None
        }
    }

    // Start a dual-protocol TCP + UDP server
    let mut s_opts = Options::builder()
        .reuse_addr(true)
        .num_event_loop(2)
        .build();
    let addrs = s_opts
        .normalize(&["tcp://127.0.0.1:0", "udp://127.0.0.1:0"])
        .unwrap();
    let (mut engine, s_handle) = EngineBuilder::builder()
        .address(addrs)
        .build::<LineEchoServer>(s_opts)
        .unwrap();

    let st = thread::spawn(move || engine.run().unwrap());
    assert!(s_handle.wait_ready_timeout(Duration::from_secs(3)));
    let bound = s_handle.local_addrs();
    assert_eq!(bound.len(), 2);
    let tcp_url = bound[0].to_string();
    let udp_url = bound[1].to_string();

    // Start Client
    let c_opts = Options::builder().num_event_loop(2).build();
    let mut client = ClientBuilder::new()
        .build::<RecordingClient>(c_opts)
        .unwrap();
    client.start().unwrap();

    let tcp_gfd = client.dial(&tcp_url).unwrap();
    let udp_gfd = client.dial(&udp_url).unwrap();
    assert_eq!(client.count_connections(), 2);

    client
        .handler()
        .async_write(tcp_gfd, Bytes::from_static(b"hello-tcp\n"))
        .unwrap();
    client
        .handler()
        .async_write(udp_gfd, Bytes::from_static(b"hello-udp"))
        .unwrap();

    for _ in 0..100 {
        if RECEIVED.lock().unwrap().len() >= 2 {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }

    let msgs = RECEIVED.lock().unwrap().clone();
    assert!(msgs.iter().any(|m| m == "hello-tcp\n"), "got: {:?}", msgs);
    assert!(msgs.iter().any(|m| m == "hello-udp"), "got: {:?}", msgs);

    client.stop();
    s_handle.shutdown();
    st.join().unwrap();
}

#[test]
fn test_outbound_backpressure_and_logger_file() {
    static BACKPRESSURE_HIT: AtomicBool = AtomicBool::new(false);

    struct FloodHandler;

    impl EventHandler for FloodHandler {
        fn init(_engine: Arc<EngineHandler>, _options: Arc<Options>) -> (Self, Action) {
            BACKPRESSURE_HIT.store(false, Ordering::SeqCst);
            (FloodHandler, Action::None)
        }

        fn on_open(&self, conn: &mut Connection) -> Action {
            // Write large chunks until kernel buffer fills and max_write_buffer_size triggers WouldBlock
            let chunk = Bytes::from(vec![b'X'; 8192]);
            for _ in 0..5000 {
                match conn.write_bytes(chunk.clone()) {
                    Ok(_) => {}
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        BACKPRESSURE_HIT.store(true, Ordering::SeqCst);
                        assert!(conn.outbound_buffered() <= 16 * 1024);
                        break;
                    }
                    Err(_) => break,
                }
            }
            Action::None
        }
    }

    let log_path = std::env::temp_dir().join(format!(
        "rnet_engine_log_{}.log",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&log_path);

    let mut opts = Options::builder()
        .reuse_addr(true)
        .num_event_loop(1)
        .max_write_buffer_size(16 * 1024)
        .log_level(Level::Info)
        .log_path(log_path.to_string_lossy().to_string())
        .build();
    let addrs = opts.normalize(&["tcp://127.0.0.1:0"]).unwrap();
    let (mut engine, handle) = EngineBuilder::builder()
        .address(addrs)
        .build::<FloodHandler>(opts)
        .unwrap();

    let t = thread::spawn(move || engine.run().unwrap());
    assert!(handle.wait_ready_timeout(Duration::from_secs(3)));
    let addr = handle.local_addrs()[0].as_socket_addr().unwrap();

    // Connect and deliberately do NOT read so the send buffer backs up!
    let _stalled_client = TcpStream::connect(addr).unwrap();

    for _ in 0..100 {
        if BACKPRESSURE_HIT.load(Ordering::SeqCst) {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(BACKPRESSURE_HIT.load(Ordering::SeqCst));

    handle.shutdown();
    t.join().unwrap();

    let log_content = std::fs::read_to_string(&log_path).unwrap();
    assert!(log_content.contains("Engine starting with 1 IO workers"));
    let _ = std::fs::remove_file(&log_path);
}
