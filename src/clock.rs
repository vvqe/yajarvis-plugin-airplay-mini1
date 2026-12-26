//! Часы отправителя: NTP-подобный обмен AirPlay 1 и PTP из AirPlay 2.
use std::{
    collections::{HashMap, VecDeque},
    net::{IpAddr, SocketAddr, UdpSocket},
    sync::{Arc, Mutex, OnceLock, atomic::{AtomicBool, Ordering}},
    time::{Duration, Instant},
};

/// Монотонное местное время, нс.
pub fn now() -> i64 {
    static BASE: OnceLock<Instant> = OnceLock::new();
    BASE.get_or_init(Instant::now).elapsed().as_nanos() as i64
}

/// Идентификатор часов NTP. Настоящие часы PTP нулём не бывают.
pub const NTP: u64 = 0;
const WINDOW: usize = 8;

/// Для каждых часов — «местное минус удалённое» по обмену с наименьшей задержкой из последних.
#[derive(Default)]
pub struct Clocks(Mutex<HashMap<u64, VecDeque<(i64, i64)>>>);

impl Clocks {
    pub fn add(&self, id: u64, offset: i64, delay: i64) {
        let mut map = self.0.lock().unwrap();
        if map.len() > 16 && !map.contains_key(&id) {
            map.clear();
        }
        let q = map.entry(id).or_default();
        // Скачок эпохи: старые замеры больше ничего не значат.
        if q.back().is_some_and(|(o, _)| (o - offset).abs() > 1_000_000_000) {
            q.clear();
        }
        q.push_back((offset, delay));
        if q.len() > WINDOW {
            q.pop_front();
        }
    }
    fn offset(&self, id: u64) -> Option<i64> {
        self.0.lock().unwrap().get(&id)?.iter().min_by_key(|(_, d)| *d).map(|(o, _)| *o)
    }
    #[cfg(test)]
    pub fn known(&self, id: u64) -> bool {
        self.offset(id).is_some()
    }
    pub fn local(&self, id: u64, remote: i64) -> Option<i64> {
        Some(remote.wrapping_add(self.offset(id)?))
    }
    pub fn reset(&self) {
        self.0.lock().unwrap().clear();
    }
}

pub fn ntp_to_ns(b: &[u8]) -> i64 {
    let s = u32::from_be_bytes(b[..4].try_into().unwrap()) as i64;
    let f = u32::from_be_bytes(b[4..8].try_into().unwrap()) as i64;
    s * 1_000_000_000 + ((f * 1_000_000_000) >> 32)
}

pub fn ns_to_ntp(ns: i64) -> [u8; 8] {
    let (s, f) = (ns / 1_000_000_000, ns % 1_000_000_000);
    let mut b = [0; 8];
    b[..4].copy_from_slice(&(s as u32).to_be_bytes());
    b[4..].copy_from_slice(&((((f as u64) << 32) / 1_000_000_000) as u32).to_be_bytes());
    b
}

/// Опрашивает порт времени отправителя: сначала часто, потом раз в 3 секунды.
pub fn run_ntp(sock: UdpSocket, peer: SocketAddr, clocks: Arc<Clocks>, stop: Arc<AtomicBool>) {
    let _ = sock.set_read_timeout(Some(Duration::from_millis(200)));
    let mut buf = [0; 128];
    let mut sent = 0u32;
    let mut next = now();
    while !stop.load(Ordering::Relaxed) {
        if now() >= next {
            let mut req = [0u8; 32];
            req[..4].copy_from_slice(&[0x80, 0xd2, 0, 7]);
            req[24..].copy_from_slice(&ns_to_ntp(now()));
            let _ = sock.send_to(&req, peer);
            sent += 1;
            next = now() + if sent < 6 { 150_000_000 } else { 3_000_000_000 };
        }
        if let Ok((n, from)) = sock.recv_from(&mut buf)
            && n >= 32 && from.ip() == peer.ip() && buf[1] & 0x7f == 0x53
        {
            let t4 = now();
            let (t1, t2, t3) = (ntp_to_ns(&buf[8..16]), ntp_to_ns(&buf[16..24]), ntp_to_ns(&buf[24..32]));
            let delay = (t4 - t1) - (t3 - t2);
            if (0..500_000_000).contains(&delay) {
                clocks.add(NTP, ((t1 - t2) + (t4 - t3)) / 2, delay);
            }
        }
    }
}

/// Подчинённые часы PTP. Порты 319 и 320 одни на всё устройство, поэтому живут вместе с приёмником.
pub struct Ptp {
    allowed: Mutex<Vec<IpAddr>>,
    clocks: Arc<Clocks>,
    identity: [u8; 8],
    state: Mutex<PtpState>,
}

#[derive(Default)]
struct PtpState {
    source: Option<(SocketAddr, [u8; 10])>,
    master: u64,
    sync: Option<(u16, i64, i64)>,
    forward: Option<i64>,
    request: Option<(u16, i64)>,
}

fn be64(b: &[u8]) -> u64 {
    u64::from_be_bytes(b[..8].try_into().unwrap())
}

fn stamp(b: &[u8]) -> i64 {
    let s = be64(&[&[0, 0], &b[34..40]].concat()) as i64;
    s * 1_000_000_000 + u32::from_be_bytes(b[40..44].try_into().unwrap()) as i64
}

impl Ptp {
    pub fn start(clocks: Arc<Clocks>, identity: [u8; 8], stop: Arc<AtomicBool>) -> std::io::Result<Arc<Self>> {
        let event = UdpSocket::bind("0.0.0.0:319")?;
        let general = UdpSocket::bind("0.0.0.0:320")?;
        let ptp = Arc::new(Self { allowed: Mutex::default(), clocks, identity, state: Mutex::default() });
        for sock in [event.try_clone()?, general] {
            let (ptp, stop, event) = (ptp.clone(), stop.clone(), event.try_clone()?);
            sock.set_read_timeout(Some(Duration::from_millis(500)))?;
            std::thread::spawn(move || {
                let mut b = [0; 512];
                while !stop.load(Ordering::Relaxed) {
                    let Ok((n, from)) = sock.recv_from(&mut b) else { continue };
                    let at = now();
                    if let Some(req) = ptp.packet(&b[..n], from, at) {
                        let _ = event.send_to(&req, (from.ip(), 319));
                    }
                }
            });
        }
        Ok(ptp)
    }

    pub fn set_peers(&self, peers: Vec<IpAddr>) {
        let mut st = self.state.lock().unwrap();
        if st.source.is_some_and(|(a, _)| !peers.contains(&a.ip())) || peers.is_empty() {
            *st = PtpState::default();
        }
        *self.allowed.lock().unwrap() = peers;
    }

    /// Разбирает пакет, при FollowUp возвращает DelayReq.
    fn packet(&self, b: &[u8], from: SocketAddr, at: i64) -> Option<Vec<u8>> {
        if b.len() < 44 || b[1] & 15 != 2 || !self.allowed.lock().unwrap().contains(&from.ip()) {
            return None;
        }
        let kind = b[0] & 15;
        let port: [u8; 10] = b[20..30].try_into().unwrap();
        let seq = u16::from_be_bytes([b[30], b[31]]);
        let correction = (be64(&b[8..16]) as i64) >> 16;
        let mut st = self.state.lock().unwrap();
        match st.source {
            Some((a, p)) if a.ip() != from.ip() || p != port => return None,
            None => {
                *st = PtpState { source: Some((from, port)), master: be64(&port), ..Default::default() };
            }
            _ => {}
        }
        match kind {
            0 => st.sync = Some((seq, at, correction)),
            8 => {
                let (s, received, c) = st.sync?;
                if s != seq {
                    return None;
                }
                st.forward = Some(received - (stamp(b) + correction + c));
                let mut r = vec![0; 44];
                r[0] = 0x11;
                r[1] = 2;
                r[3] = 44;
                r[6] = 0x04;
                r[20..28].copy_from_slice(&self.identity);
                r[29] = 1;
                r[30..32].copy_from_slice(&seq.to_be_bytes());
                r[32] = 1;
                r[33] = 0x7f;
                st.request = Some((seq, now()));
                return Some(r);
            }
            9 if b.len() >= 54 && b[44..52] == self.identity => {
                let (s, sent) = st.request.take()?;
                let forward = st.forward.take()?;
                if s != seq {
                    return None;
                }
                let back = stamp(b) + correction - sent;
                let delay = (forward + back) / 2;
                if (-2_000_000..500_000_000).contains(&delay) {
                    self.clocks.add(st.master, (forward - back) / 2, delay);
                    let source = be64(&port);
                    if source != st.master {
                        self.clocks.add(source, (forward - back) / 2, delay);
                    }
                }
            }
            11 if b.len() >= 61 => {
                let gm = be64(&b[53..61]);
                if gm != 0 && gm != st.master {
                    st.master = gm;
                    (st.sync, st.forward, st.request) = (None, None, None);
                }
            }
            _ => {}
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ntp_conversion() {
        let ns = 3_900_000_123_456_789_000 / 1000 * 1000;
        assert!((ntp_to_ns(&ns_to_ntp(ns)) - ns).abs() < 2);
    }

    #[test]
    fn ptp_offset_follows_grandmaster() {
        let clocks = Arc::new(Clocks::default());
        let ptp = Ptp { allowed: Mutex::new(vec!["10.0.0.2".parse().unwrap()]), clocks: clocks.clone(), identity: [9; 8], state: Mutex::default() };
        let from: SocketAddr = "10.0.0.2:319".parse().unwrap();
        let header = |kind: u8, seq: u16, len: usize| {
            let mut b = vec![0u8; len];
            (b[0], b[1]) = (0x10 | kind, 2);
            b[20..28].copy_from_slice(&[1; 8]);
            b[29] = 1;
            b[30..32].copy_from_slice(&seq.to_be_bytes());
            b
        };
        let put = |b: &mut [u8], ns: i64| {
            b[34..40].copy_from_slice(&(ns / 1_000_000_000).to_be_bytes()[2..]);
            b[40..44].copy_from_slice(&((ns % 1_000_000_000) as u32).to_be_bytes());
        };
        let mut ann = header(11, 1, 64);
        ann[53..61].copy_from_slice(&[7; 8]);
        ptp.packet(&ann, from, now());
        // Часы отправителя впереди на 1000 с, задержка в каждую сторону 2 мс.
        let ahead = 1_000_000_000_000;
        let t = now();
        ptp.packet(&header(0, 5, 44), from, t);
        let mut f = header(8, 5, 44);
        put(&mut f, t - 2_000_000 + ahead);
        let req = ptp.packet(&f, from, t).unwrap();
        assert_eq!((req[0], req.len()), (0x11, 44));
        let mut r = header(9, 5, 54);
        put(&mut r, now() + 2_000_000 + ahead);
        r[44..52].copy_from_slice(&[9; 8]);
        ptp.packet(&r, from, now());
        let id = u64::from_be_bytes([7; 8]);
        assert!((clocks.local(id, ahead).unwrap()).abs() < 1_000_000);
        assert!(ptp.packet(&header(0, 1, 44), "10.0.0.3:319".parse().unwrap(), t).is_none());
        assert!(!clocks.known(3));
    }
}
