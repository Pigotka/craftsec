// UDP relay that takes as long as a real cable: wire LISTEN_PORT HOST_PORT MBPS SECONDS
use std::collections::VecDeque;
use std::net::{SocketAddr, UdpSocket};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[link(name = "ws2_32")]
extern "system" {
    fn setsockopt(s: usize, level: i32, name: i32, val: *const i32, len: i32) -> i32;
}

/// Large buffers for sending and receiving, or the relay itself loses packets.
fn roomy(s: &UdpSocket) {
    use std::os::windows::io::AsRawSocket;
    for name in [0x1001, 0x1002] {
        assert_eq!(unsafe { setsockopt(s.as_raw_socket() as usize, 0xffff, name, &(8 << 20), 4) }, 0);
    }
}

fn way(from: Arc<UdpSocket>, to: Arc<UdpSocket>, peer: Arc<Mutex<Option<SocketAddr>>>, up: bool, mbps: f64, secs: u64) {
    let (born, mut free, mut q) = (Instant::now(), Instant::now(), VecDeque::<(Instant, Vec<u8>)>::new());
    let mut b = [0u8; 2048];
    from.set_nonblocking(true).unwrap();
    while born.elapsed() < Duration::from_secs(secs) {
        let mut idle = true;
        while let Ok((n, a)) = from.recv_from(&mut b) {
            if up {
                *peer.lock().unwrap() = Some(a);
            }
            let now = Instant::now();
            // Ethernet, IP and UDP add 66 bytes to each packet.
            free = free.max(now) + Duration::from_secs_f64((n + 66) as f64 * 8.0 / mbps / 1e6);
            q.push_back((free, b[..n].to_vec()));
            idle = false;
        }
        while q.front().is_some_and(|(t, _)| *t <= Instant::now()) {
            let (_, d) = q.pop_front().unwrap();
            let _ = if up { to.send(&d) } else { to.send_to(&d, peer.lock().unwrap().unwrap()) };
            idle = false;
        }
        if idle && q.is_empty() {
            std::thread::sleep(Duration::from_micros(if up { 500 } else { 20 }));
        }
    }
}

fn main() {
    let a: Vec<u64> = std::env::args().skip(1).map(|x| x.parse().unwrap()).collect();
    let near = Arc::new(UdpSocket::bind(("127.0.0.1", a[0] as u16)).unwrap());
    let far = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
    far.connect(("127.0.0.1", a[1] as u16)).unwrap();
    roomy(&near);
    roomy(&far);
    let peer = Arc::new(Mutex::new(None));
    let (n, f, p, m, s) = (near.clone(), far.clone(), peer.clone(), a[2] as f64, a[3]);
    let t = std::thread::spawn(move || way(n, f, p, true, m, s));
    way(far, near, peer, false, m, s);
    t.join().unwrap();
}
