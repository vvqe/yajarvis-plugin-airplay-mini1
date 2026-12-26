//! Тестовый отправитель AirPlay 2: временное сопряжение, PTP, буферизованный AAC, команды с колонки.
//! Запускается из tests/e2e.sh в отдельном сетевом пространстве.
use crate::{
    clock,
    crypto::{Channel, Tlv, seal, tests::srp_client},
    remote::{dict, encode},
};
use plist::Value;
use std::{
    io::{Read, Write},
    net::{SocketAddr, TcpStream, UdpSocket},
    time::Duration,
};

struct Client {
    s: TcpStream,
    crypt: Option<(Channel, Channel)>,
    cseq: u32,
}

impl Client {
    fn call(&mut self, method: &str, path: &str, kind: &str, body: &[u8]) -> (u16, String, Vec<u8>) {
        self.cseq += 1;
        let mut m = format!("{method} {path} RTSP/1.0\r\nCSeq: {}\r\nX-Apple-Client-Name: Test\r\nContent-Type: {kind}\r\nContent-Length: {}\r\n\r\n", self.cseq, body.len()).into_bytes();
        m.extend(body);
        if let Some((send, _)) = &mut self.crypt {
            m = send.encrypt(&m);
        }
        self.s.write_all(&m).unwrap();
        let (mut raw, mut text) = (vec![], vec![]);
        loop {
            let mut b = [0; 4096];
            let n = self.s.read(&mut b).unwrap();
            assert!(n > 0, "соединение закрыто на {method} {path}");
            raw.extend(&b[..n]);
            match &mut self.crypt {
                Some((_, recv)) => {
                    while let Some(p) = recv.decrypt(&mut raw).unwrap() {
                        text.extend(p);
                    }
                }
                None => text.append(&mut raw),
            }
            if let Some(i) = text.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&text[..i]).into_owned();
                let len: usize = head.lines().find_map(|l| l.strip_prefix("Content-Length: ")?.parse().ok()).unwrap_or(0);
                if text.len() >= i + 4 + len {
                    let code = head.split(' ').nth(1).unwrap().parse().unwrap();
                    return (code, head, text[i + 4..i + 4 + len].to_vec());
                }
            }
        }
    }
    fn plist(&mut self, method: &str, path: &str, v: Value) -> Value {
        let (code, head, body) = self.call(method, path, "application/x-apple-binary-plist", &encode(&v));
        assert_eq!(code, 200, "{method}: {head}");
        if body.is_empty() { Value::Boolean(true) } else { Value::from_reader(std::io::Cursor::new(body)).unwrap() }
    }
}

const CLOCK_ID: [u8; 8] = [2, 0, 0, 0xff, 0xfe, 0, 0, 7];

/// Часы отправителя: впереди местных на EPOCH, чтобы проверить пересчёт.
const EPOCH: i64 = 5_000_000_000_000;
fn wall() -> i64 {
    monotonic() + EPOCH
}
/// CLOCK_MONOTONIC общий для обоих сетевых пространств и fake-aplay.
fn monotonic() -> i64 {
    let mut t: libc::timespec = unsafe { std::mem::zeroed() };
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut t) };
    t.tv_sec * 1_000_000_000 + t.tv_nsec
}

fn ptp_master(to: SocketAddr) {
    let event = UdpSocket::bind("0.0.0.0:319").unwrap();
    let general = UdpSocket::bind("0.0.0.0:320").unwrap();
    let head = |kind: u8, seq: u16, len: usize| {
        let mut b = vec![0u8; len];
        (b[0], b[1], b[3]) = (0x10 | kind, 2, len as u8);
        b[20..28].copy_from_slice(&CLOCK_ID);
        b[29] = 1;
        b[30..32].copy_from_slice(&seq.to_be_bytes());
        b
    };
    let put = |b: &mut [u8], ns: i64| {
        b[34..40].copy_from_slice(&(ns / 1_000_000_000).to_be_bytes()[2..]);
        b[40..44].copy_from_slice(&((ns % 1_000_000_000) as u32).to_be_bytes());
    };
    let (e2, g2) = (event.try_clone().unwrap(), general.try_clone().unwrap());
    std::thread::spawn(move || {
        let mut b = [0; 256];
        while let Ok((n, from)) = e2.recv_from(&mut b) {
            if n >= 44 && b[0] & 15 == 1 {
                let mut r = head(9, u16::from_be_bytes([b[30], b[31]]), 54);
                put(&mut r, wall());
                r[44..54].copy_from_slice(&b[20..30]);
                g2.send_to(&r, (from.ip(), 320)).unwrap();
            }
        }
    });
    std::thread::spawn(move || {
        for seq in 0u16.. {
            let mut a = head(11, seq, 64);
            a[53..61].copy_from_slice(&CLOCK_ID);
            let _ = general.send_to(&a, (to.ip(), 320));
            let mut s = head(0, seq, 44);
            s[6] = 2;
            let at = wall();
            let _ = event.send_to(&s, (to.ip(), 319));
            let mut f = head(8, seq, 44);
            put(&mut f, at);
            let _ = general.send_to(&f, (to.ip(), 320));
            std::thread::sleep(Duration::from_millis(125));
        }
    });
}

fn adts(file: &str) -> Vec<Vec<u8>> {
    let b = std::fs::read(file).unwrap();
    let (mut i, mut out) = (0, vec![]);
    while i + 7 < b.len() {
        let n = (b[i + 3] as usize & 3) << 11 | (b[i + 4] as usize) << 3 | b[i + 5] as usize >> 5;
        out.push(b[i + 7..i + n].to_vec());
        i += n;
    }
    out
}

/// Печатает, когда по часам CLOCK_MONOTONIC должен прозвучать первый отсчёт.
#[test]
#[ignore = "нужны две сети: tests/e2e.sh"]
fn airplay2_sender() {
    let to: SocketAddr = std::env::var("TARGET").unwrap().parse().unwrap();
    let frames = adts(&std::env::var("AAC").unwrap());
    let s = TcpStream::connect(to).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut c = Client { s, crypt: None, cseq: 0 };
    let (code, _, info) = c.call("GET", "/info", "", &[]);
    assert_eq!(code, 200);
    let info = Value::from_reader(std::io::Cursor::new(info)).unwrap();
    assert!(info.as_dictionary().unwrap().contains_key("features"));
    assert_eq!(c.call("SETUP", "rtsp://x/1", "", &[]).0, 470, "до сопряжения управлять нельзя");

    // Временное сопряжение.
    let bin = "application/octet-stream";
    let (_, _, r) = c.call("POST", "/pair-setup", bin, &Tlv::default().with(0, [0]).with(6, [1]).with(19, [0x10]).encode());
    let r = Tlv::parse(&r).unwrap();
    let (a, m1, key) = srp_client(r.get(2), r.get(3), "3939");
    let (_, _, r) = c.call("POST", "/pair-setup", bin, &Tlv::default().with(6, [3]).with(3, a).with(4, m1).encode());
    assert_eq!(Tlv::parse(&r).unwrap().get(4).len(), 64);
    c.crypt = Some((
        Channel::new(&key, "Control-Salt", "Control-Write-Encryption-Key"),
        Channel::new(&key, "Control-Salt", "Control-Read-Encryption-Key"),
    ));
    let mut fp = [0u8; 16];
    fp[4] = 3;
    assert_eq!(c.call("POST", "/fp-setup", bin, &fp).2.len(), 142);

    ptp_master(to);
    let text = |s: &str| Value::String(s.into());
    let r = c.plist("SETUP", "rtsp://x/1", dict([("timingProtocol", text("PTP")), ("groupUUID", text("G-1"))]));
    let port = r.as_dictionary().unwrap()["eventPort"].as_unsigned_integer().unwrap() as u16;
    let mut events = TcpStream::connect((to.ip(), port)).unwrap();
    c.plist("SETPEERS", "/", Value::Array(vec![text(&c.s.local_addr().unwrap().ip().to_string())]));
    c.plist("RECORD", "/", dict([]));
    let shk = [42u8; 32];
    let r = c.plist("SETUP", "rtsp://x/1", dict([("streams", Value::Array(vec![dict([
        ("type", Value::from(103u64)), ("ct", Value::from(4u64)), ("audioFormat", Value::from(1u64 << 22)),
        ("spf", Value::from(1024u64)), ("shk", Value::Data(shk.to_vec())),
    ])]))]));
    let port = r.as_dictionary().unwrap()["streams"].as_array().unwrap()[0].as_dictionary().unwrap()["dataPort"].as_unsigned_integer().unwrap();
    assert_eq!(c.call("SET_PARAMETER", "/", "text/parameters", b"volume: 0.0\r\n").0, 200);
    let tag = |t: &[u8], v: &[u8]| [t, &(v.len() as u32).to_be_bytes(), v].concat();
    let meta = tag(b"mlit", &[tag(b"minm", b"Song"), tag(b"asar", b"Band"), tag(b"astm", &200_000u32.to_be_bytes())].concat());
    assert_eq!(c.call("SET_PARAMETER", "/", "application/x-dmap-tagged", &meta).0, 200);

    let mut data = TcpStream::connect((to.ip(), port as u16)).unwrap();
    let start_ts = u32::MAX - 40_000; // заодно проверяем переполнение метки
    let start_seq = 0xff_fff0u32;
    let total = frames.len();
    std::thread::spawn(move || {
        for (i, f) in frames.iter().enumerate() {
            let mut p = vec![0x80];
            p.extend(&(start_seq.wrapping_add(i as u32) & 0xff_ffff).to_be_bytes()[1..]);
            p.extend(start_ts.wrapping_add(i as u32 * 1024).to_be_bytes());
            p.extend([0; 4]);
            let nonce = (i as u64).to_le_bytes();
            let body = seal(&shk, &nonce, f, &p[4..12]);
            p.extend(body);
            p.extend(nonce);
            data.write_all(&(p.len() as u16 + 2).to_be_bytes()).unwrap();
            data.write_all(&p).unwrap();
        }
        std::thread::sleep(Duration::from_secs(60));
    });
    std::thread::sleep(Duration::from_millis(800));
    let id = u64::from_be_bytes(CLOCK_ID);
    let anchor = |c: &mut Client, rtp: u32, at: i64| {
        let ns = at + EPOCH;
        let frac = (((ns % 1_000_000_000) as u128) << 64) / 1_000_000_000;
        c.plist("SETRATEANCHORTIME", "/", dict([
            ("rate", Value::from(1u64)), ("rtpTime", Value::from(rtp as u64)), ("networkTimeSecs", Value::from((ns / 1_000_000_000) as u64)),
            ("networkTimeFrac", Value::from(frac as u64)), ("networkTimeTimelineID", Value::from(id)),
        ]));
    };
    let first = monotonic() + 500_000_000;
    anchor(&mut c, start_ts, first);
    println!("FIRST {first} {total}");
    std::thread::sleep(Duration::from_secs(5));

    // Пауза и продолжение с того же места.
    c.plist("SETRATEANCHORTIME", "/", dict([("rate", Value::from(0u64))]));
    let paused = monotonic();
    let played = ((paused - first) as i128 * 44100 / 1_000_000_000) as u32;
    println!("PAUSE {paused}");
    std::thread::sleep(Duration::from_millis(1000));
    let again = monotonic() + 300_000_000;
    anchor(&mut c, start_ts.wrapping_add(played), again);
    println!("RESUME {again} {played}");
    std::thread::sleep(Duration::from_secs(3));

    // Команда с колонки приходит по каналу событий (SIGUSR1 не нужен: проверяем сам канал).
    events.set_read_timeout(Some(Duration::from_millis(300))).unwrap();
    let mut b = [0; 16];
    assert!(events.read(&mut b).is_err(), "лишние данные в канале событий");
    c.plist("TEARDOWN", "rtsp://x/1", dict([("streams", Value::Array(vec![]))]));
    c.plist("TEARDOWN", "rtsp://x/1", dict([]));
    let _ = clock::now();
}

#[test]
fn events_channel_delivers_volume() {
    use crate::remote::{Action, Events};
    let secret = [5u8; 32];
    let ev = Events::listen("127.0.0.1".parse().unwrap(), &secret, Default::default()).unwrap();
    *ev.group.lock().unwrap() = "GROUP".into();
    let mut s = TcpStream::connect(("127.0.0.1", ev.port)).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    let t = std::thread::spawn(move || {
        let mut recv = Channel::new(&secret, "Events-Salt", "Events-Write-Encryption-Key");
        let mut send = Channel::new(&secret, "Events-Salt", "Events-Read-Encryption-Key");
        let (mut raw, mut text, mut b) = (vec![], vec![], [0; 4096]);
        while !text.windows(8).any(|w| w == b"bplist00") {
            let n = s.read(&mut b).unwrap();
            raw.extend(&b[..n]);
            while let Some(p) = recv.decrypt(&mut raw).unwrap() {
                text.extend(p);
            }
        }
        s.write_all(&send.encrypt(b"RTSP/1.0 200 OK\r\nContent-Length: 0\r\n\r\n")).unwrap();
        let i = text.windows(8).position(|w| w == b"bplist00").unwrap();
        Value::from_reader(std::io::Cursor::new(text[i..].to_vec())).unwrap()
    });
    ev.send(Action::Volume(0.25)).unwrap();
    let v = t.join().unwrap();
    let d = v.as_dictionary().unwrap();
    assert_eq!((d["value"].as_string(), d["volume"].as_real()), (Some("dvlc"), Some(0.25)));
}
