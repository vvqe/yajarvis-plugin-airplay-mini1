//! Управляющее соединение: одна дверь для отправителей AirPlay 1 и AirPlay 2.
use crate::{
    audio::{Format, Player},
    clock::{self, NTP, Ptp},
    crypto::{self, AirPort, Channel, Srp, Tlv},
    remote::{Action, Events, dict, encode},
};
use base64::{Engine, engine::general_purpose::{STANDARD as B64, STANDARD_NO_PAD as B64N}};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use plist::Value;
use std::{
    collections::HashMap,
    io::{Read, Write},
    net::{IpAddr, SocketAddr, TcpListener, TcpStream, UdpSocket},
    path::PathBuf,
    sync::{Arc, Mutex, atomic::{AtomicBool, AtomicU64, Ordering}},
    time::Duration,
};

const PIN: &str = "3939";
const PLIST: &str = "application/x-apple-binary-plist";
const MAX_BODY: usize = 8 << 20;

/// Возможности AirPlay 2: звук, буфер, PTP, сопряжение HomeKit, название трека и обложка.
pub const FEATURES: u64 = {
    let bits = [9, 14, 15, 16, 17, 19, 20, 30, 38, 40, 41, 46, 47, 48];
    let (mut v, mut i) = (0, 0);
    while i < bits.len() {
        v |= 1 << bits[i];
        i += 1;
    }
    v
};

pub struct Identity {
    /// Модель, по которой отправитель выбирает значок.
    pub model: &'static str,
    pub name: String,
    pub mac: [u8; 6],
    pub uuid: String,
    pub key: SigningKey,
    pub dir: PathBuf,
}

impl Identity {
    pub fn device_id(&self) -> String {
        self.mac.map(|b| format!("{b:02X}")).join(":")
    }
}

#[derive(Clone, Default, Debug, PartialEq)]
pub struct Track {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub cover: Option<String>,
    pub duration: f64,
    /// Позиция в секундах и местное время, когда она была верна.
    pub position: Option<(f64, i64)>,
}

/// Отправитель, который сейчас владеет звуком.
pub struct Session {
    pub id: u64,
    pub peer: IpAddr,
    pub client: String,
    pub dacp: Mutex<Option<(String, String)>>,
    pub events: Mutex<Option<Arc<Events>>>,
    pub track: Mutex<Track>,
    stop: Arc<AtomicBool>,
    socket: TcpStream,
}

impl Session {
    /// Есть ли у отправителя пульт.
    pub fn remote(&self) -> bool {
        self.events.lock().unwrap().is_some() || self.dacp.lock().unwrap().is_some()
    }
}

pub struct Core {
    pub identity: Identity,
    pub v2: bool,
    pub player: Arc<Player>,
    pub station: Arc<crate::station::Station>,
    pub ptp: Option<Arc<Ptp>>,
    pub airport: AirPort,
    pub active: Mutex<Option<Arc<Session>>>,
    pub changed: Box<dyn Fn() + Send + Sync>,
    pub stop: Arc<AtomicBool>,
    pub verbose: bool,
}

static NEXT: AtomicU64 = AtomicU64::new(1);

impl Core {
    pub fn serve(self: Arc<Self>, listener: TcpListener) {
        let _ = listener.set_nonblocking(true);
        let count = Arc::new(());
        while !self.stop.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((s, peer)) if Arc::strong_count(&count) <= 16 => {
                    let (core, guard) = (self.clone(), count.clone());
                    std::thread::spawn(move || {
                        let _guard = guard;
                        let _ = s.set_nonblocking(false);
                        let _ = s.set_nodelay(true);
                        if let Err(e) = Conn::new(core.clone(), s, peer).and_then(|mut c| c.run())
                            && core.verbose
                        {
                            eprintln!("airplay: {peer}: {e}");
                        }
                    });
                }
                Ok(_) => {}
                Err(_) => std::thread::sleep(Duration::from_millis(50)),
            }
        }
        if let Some(s) = self.active.lock().unwrap().take() {
            self.end(&s);
        }
    }
    pub fn end(&self, s: &Session) {
        s.stop.store(true, Ordering::Relaxed);
        self.player.close(s.id);
        let _ = s.socket.shutdown(std::net::Shutdown::Both);
    }
}

#[derive(Default)]
struct Request {
    method: String,
    uri: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

impl Request {
    fn header(&self, k: &str) -> &str {
        self.headers.get(k).map_or("", String::as_str)
    }
}

struct Reply {
    code: u16,
    headers: Vec<(&'static str, String)>,
    body: Vec<u8>,
}

impl Reply {
    fn ok() -> Self {
        Self::code(200)
    }
    fn code(code: u16) -> Self {
        Self { code, headers: vec![], body: vec![] }
    }
    fn body(kind: &str, body: Vec<u8>) -> Self {
        Self { code: 200, headers: vec![("Content-Type", kind.into())], body }
    }
    fn plist(v: Value) -> Self {
        Self::body(PLIST, encode(&v))
    }
}

type Res<T> = Result<T, String>;

struct Conn {
    core: Arc<Core>,
    s: TcpStream,
    peer: SocketAddr,
    local: IpAddr,
    raw: Vec<u8>,
    plain: Vec<u8>,
    crypt: Option<(Channel, Channel)>,
    pending: Option<Vec<u8>>,
    secret: Vec<u8>,
    srp: Option<Srp>,
    srp_key: Vec<u8>,
    verify: Option<([u8; 32], [u8; 32], [u8; 32])>,
    session: Option<Arc<Session>>,
    // AirPlay 1
    format: Option<Format>,
    aes: Option<([u8; 16], [u8; 16])>,
    // AirPlay 2
    clock: u64,
    stream: Arc<AtomicBool>,
    /// Канал управления: от HomePod его ждут рядом с музыкой или вместо неё.
    control: Arc<AtomicBool>,
    control_events: Option<Arc<Events>>,
}

fn unmap(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v) => v.to_ipv4_mapped().map_or(ip, IpAddr::V4),
        v => v,
    }
}

impl Conn {
    fn new(core: Arc<Core>, s: TcpStream, mut peer: SocketAddr) -> Res<Self> {
        peer.set_ip(unmap(peer.ip()));
        let local = unmap(s.local_addr().map_err(|e| e.to_string())?.ip());
        let _ = s.set_write_timeout(Some(Duration::from_secs(10)));
        // Телефон ушёл из сети не попрощавшись: заметим за минуту и освободим колонку.
        for (level, name, v) in [
            (libc::SOL_SOCKET, libc::SO_KEEPALIVE, 1),
            (libc::IPPROTO_TCP, libc::TCP_KEEPIDLE, 30),
            (libc::IPPROTO_TCP, libc::TCP_KEEPINTVL, 10),
            (libc::IPPROTO_TCP, libc::TCP_KEEPCNT, 3),
        ] {
            let v: libc::c_int = v;
            unsafe { libc::setsockopt(std::os::fd::AsRawFd::as_raw_fd(&s), level, name, (&raw const v).cast(), 4) };
        }
        Ok(Self {
            core, s, peer, local,
            raw: vec![], plain: vec![], crypt: None, pending: None, secret: vec![],
            srp: None, srp_key: vec![], verify: None, session: None, format: None, aes: None, clock: NTP,
            stream: Arc::new(AtomicBool::new(true)), control: Arc::default(), control_events: None,
        })
    }

    fn fill(&mut self) -> Res<()> {
        loop {
            match &mut self.crypt {
                Some((recv, _)) => {
                    if let Some(p) = recv.decrypt(&mut self.raw)? {
                        self.plain.extend(p);
                        return Ok(());
                    }
                }
                None if !self.raw.is_empty() => {
                    self.plain.append(&mut self.raw);
                    return Ok(());
                }
                None => {}
            }
            let mut b = [0; 8192];
            // Пока отправитель владеет звуком, он может молчать сколько угодно.
            let wait = if self.session.is_some() { None } else { Some(Duration::from_secs(300)) };
            let _ = self.s.set_read_timeout(wait);
            let n = self.s.read(&mut b).map_err(|e| e.to_string())?;
            if n == 0 {
                return Err("соединение закрыто".into());
            }
            self.raw.extend_from_slice(&b[..n]);
        }
    }

    fn read(&mut self) -> Res<Request> {
        let end = loop {
            if let Some(i) = self.plain.windows(4).position(|w| w == b"\r\n\r\n") {
                break i;
            }
            if self.plain.len() > 65536 {
                return Err("слишком длинный заголовок".into());
            }
            self.fill()?;
        };
        let head = String::from_utf8_lossy(&self.plain[..end]).into_owned();
        self.plain.drain(..end + 4);
        let mut lines = head.lines();
        let mut first = lines.next().unwrap_or("").split_whitespace();
        let mut r = Request { method: first.next().unwrap_or("").into(), uri: first.next().unwrap_or("").into(), ..Default::default() };
        for (k, v) in lines.filter_map(|l| l.split_once(':')) {
            r.headers.insert(k.trim().to_ascii_lowercase(), v.trim().into());
        }
        let n: usize = r.header("content-length").parse().unwrap_or(0);
        if n > MAX_BODY {
            return Err("слишком большое тело".into());
        }
        while self.plain.len() < n {
            self.fill()?;
        }
        r.body = self.plain.drain(..n).collect();
        Ok(r)
    }

    fn run(&mut self) -> Res<()> {
        loop {
            let req = self.read()?;
            let reply = self.handle(&req);
            if self.core.verbose {
                // Тела и ключи в журнал не пишем.
                eprintln!("airplay: {} {} {} -> {}", self.peer.ip(), req.method, req.uri.chars().take(60).collect::<String>(), reply.code);
            }
            let reason = match reply.code {
                200 => "OK",
                400 => "Bad Request",
                404 => "Not Found",
                453 => "Not Enough Bandwidth",
                470 => "Connection Authorization Required",
                _ => "Error",
            };
            let mut out = format!("RTSP/1.0 {} {reason}\r\nServer: AirTunes/366.0\r\n", reply.code);
            if let Some(c) = req.headers.get("cseq") {
                out += &format!("CSeq: {c}\r\n");
            }
            if let Some(c) = req.headers.get("apple-challenge")
                && let Some(a) = self.challenge(c)
            {
                out += &format!("Apple-Response: {a}\r\n");
            }
            for (k, v) in &reply.headers {
                out += &format!("{k}: {v}\r\n");
            }
            out += &format!("Content-Length: {}\r\n\r\n", reply.body.len());
            let mut out = out.into_bytes();
            out.extend(&reply.body);
            if let Some((_, send)) = &mut self.crypt {
                out = send.encrypt(&out);
            }
            self.s.write_all(&out).map_err(|e| e.to_string())?;
            if let Some(secret) = self.pending.take() {
                self.crypt = Some((
                    Channel::new(&secret, "Control-Salt", "Control-Write-Encryption-Key"),
                    Channel::new(&secret, "Control-Salt", "Control-Read-Encryption-Key"),
                ));
                self.secret = secret;
            }
        }
    }

    fn challenge(&self, c: &str) -> Option<String> {
        let c = B64N.decode(c.trim_end_matches('=')).ok()?;
        let ip = match self.local {
            IpAddr::V4(v) => v.octets().to_vec(),
            IpAddr::V6(v) => v.octets().to_vec(),
        };
        Some(B64N.encode(self.core.airport.answer(&c, &ip, &self.core.identity.mac)?))
    }

    fn handle(&mut self, r: &Request) -> Reply {
        let path = r.uri.rsplit('/').next().unwrap_or("").split('?').next().unwrap_or("");
        if let Some(s) = &self.session
            && let (Some(id), Some(t)) = (r.headers.get("dacp-id"), r.headers.get("active-remote"))
            && id.chars().chain(t.chars()).all(|c| c.is_ascii_alphanumeric())
        {
            *s.dacp.lock().unwrap() = Some((id.clone(), t.clone()));
        }
        let v2 = self.core.v2;
        match (r.method.as_str(), path) {
            ("OPTIONS", _) => {
                let mut m = "ANNOUNCE, SETUP, RECORD, PAUSE, FLUSH, TEARDOWN, OPTIONS, GET_PARAMETER, SET_PARAMETER".to_string();
                if v2 {
                    m += ", GET, POST, SETPEERS, SETPEERSX, SETRATEANCHORTIME, FLUSHBUFFERED";
                }
                Reply { headers: vec![("Public", m)], ..Reply::ok() }
            }
            ("ANNOUNCE", _) => self.announce(r).unwrap_or_else(|e| self.bad(e)),
            ("GET", "info") if v2 => self.info(),
            ("POST", "pair-setup") if v2 => self.pair_setup(&r.body).unwrap_or_else(|e| self.bad(e)),
            ("POST", "pair-verify") if v2 => self.pair_verify(&r.body).unwrap_or_else(|e| self.bad(e)),
            ("POST", "fp-setup") if v2 => fairplay(&r.body),
            // ПИН не показываем: временное сопряжение идёт с постоянным.
            ("POST", "pair-pin-start") if v2 => Reply::ok(),
            _ if self.format.is_some() => self.classic(r).unwrap_or_else(|e| self.bad(e)),
            _ if v2 && self.crypt.is_some() => self.modern(r, path).unwrap_or_else(|e| self.bad(e)),
            _ if v2 => Reply::code(470),
            _ => Reply::code(501),
        }
    }

    fn bad(&self, e: String) -> Reply {
        eprintln!("airplay: {}: {e}", self.peer.ip());
        Reply::code(400)
    }

    /// Новый отправитель вытесняет прежнего, как на HomePod и Apple TV.
    fn claim(&mut self, r: &Request) -> Res<Arc<Session>> {
        if let Some(s) = &self.session {
            return Ok(s.clone());
        }
        let s = Arc::new(Session {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            peer: self.peer.ip(),
            client: r.headers.get("x-apple-client-name").cloned().unwrap_or_else(|| {
                let agent = r.header("user-agent").to_lowercase();
                if ["pipewire", "pulseaudio"].iter().any(|a| agent.contains(a)) { "Звук компьютера".into() } else { String::new() }
            }),
            dacp: Mutex::default(),
            events: Mutex::default(),
            track: Mutex::default(),
            stop: Arc::default(),
            socket: self.s.try_clone().map_err(|e| e.to_string())?,
        });
        let old = self.core.active.lock().unwrap().replace(s.clone());
        if let Some(old) = old {
            self.core.end(&old);
        }
        self.core.player.clocks.reset();
        self.core.station.begin();
        self.session = Some(s.clone());
        (self.core.changed)();
        Ok(s)
    }

    fn release(&mut self) {
        self.stream.store(true, Ordering::Relaxed);
        if let Some(s) = self.session.take() {
            s.stop.store(true, Ordering::Relaxed);
            self.core.player.close(s.id);
            let mut a = self.core.active.lock().unwrap();
            if a.as_ref().is_some_and(|x| x.id == s.id) {
                *a = None;
                self.core.station.end();
                if let Some(p) = &self.core.ptp {
                    p.set_peers(vec![]);
                }
            }
            drop(a);
            (self.core.changed)();
        }
    }

    fn end_stream(&mut self) {
        self.stream.store(true, Ordering::Relaxed);
        self.stream = Arc::default();
        if let Some(s) = &self.session {
            self.core.player.close(s.id);
        }
    }

    // -------------------------------------------------------------- AirPlay 1

    fn announce(&mut self, r: &Request) -> Res<Reply> {
        let text = String::from_utf8_lossy(&r.body);
        let attr = |k: &str| text.lines().find_map(|l| l.strip_prefix("a=")?.strip_prefix(k)?.strip_prefix(':')).map(str::trim);
        let map = attr("rtpmap").ok_or("нет rtpmap")?;
        let codec = map.split_whitespace().nth(1).unwrap_or("");
        let format = if codec.eq_ignore_ascii_case("AppleLossless") {
            let f: Vec<u32> = attr("fmtp").ok_or("нет fmtp")?.split_whitespace().skip(1).filter_map(|v| v.parse().ok()).collect();
            let f: [u32; 11] = f.try_into().map_err(|_| "неверный fmtp")?;
            if f[0] == 0 || f[0] > 8192 || f[2] != 16 || f[6] != 2 || !(8000..=96000).contains(&f[10]) {
                return Err("такой ALAC не поддерживается".into());
            }
            Format::alac(f)
        } else if codec.to_ascii_uppercase().starts_with("L16") {
            let rate = codec.split('/').nth(1).and_then(|v| v.parse().ok()).unwrap_or(44100);
            if !(8000..=96000).contains(&rate) || codec.split('/').nth(2).is_some_and(|c| c != "2") {
                return Err("такой PCM не поддерживается".into());
            }
            Format::Pcm { rate }
        } else {
            return Err(format!("кодек {codec} не поддерживается"));
        };
        self.aes = match (attr("rsaaeskey"), attr("aesiv")) {
            (Some(k), Some(iv)) => {
                let dec = |s: &str| B64N.decode(s.trim_end_matches('=')).map_err(|e| e.to_string());
                let key = self.core.airport.aes_key(&dec(k)?).ok_or("ключ потока не расшифрован")?;
                Some((key, dec(iv)?.try_into().map_err(|_| "неверный IV")?))
            }
            _ if attr("fpaeskey").is_some() => return Err("шифрование FairPlay не поддерживается".into()),
            _ => None,
        };
        self.end_stream();
        self.format = Some(format);
        self.claim(r)?;
        Ok(Reply::ok())
    }

    fn classic(&mut self, r: &Request) -> Res<Reply> {
        let format = self.format.clone().ok_or("нет ANNOUNCE")?;
        let player = self.core.player.clone();
        match r.method.as_str() {
            "SETUP" => {
                let s = self.claim(r)?;
                let transport = r.header("transport");
                if transport.contains("TCP") {
                    return Ok(Reply::code(461));
                }
                let port = |k: &str| transport.split(';').find_map(|p| p.trim().strip_prefix(k)?.strip_prefix('=')?.parse::<u16>().ok());
                self.end_stream();
                player.open(s.id, format);
                let (data, control) = self.udp(&s, Wire::Classic(self.aes), port("control_port"))?;
                let timing = UdpSocket::bind("0.0.0.0:0").map_err(|e| e.to_string())?;
                let tport = timing.local_addr().map_err(|e| e.to_string())?.port();
                if let Some(p) = port("timing_port") {
                    self.timing(timing, p);
                }
                let t = format!("RTP/AVP/UDP;unicast;mode=record;server_port={data};control_port={control};timing_port={tport}");
                Ok(Reply { headers: vec![("Transport", t), ("Session", "1".into()), ("Audio-Jack-Status", "connected; type=analog".into())], ..Reply::ok() })
            }
            "RECORD" => Ok(Reply { headers: vec![("Audio-Latency", "11025".into())], ..Reply::ok() }),
            "FLUSH" | "PAUSE" => {
                self.flush(r);
                Ok(Reply::ok())
            }
            "TEARDOWN" => {
                self.release();
                self.format = None;
                Ok(Reply::ok())
            }
            "SET_PARAMETER" => self.set_parameter(r),
            "GET_PARAMETER" => Ok(self.get_parameter(r)),
            "POST" => Ok(Reply::ok()),
            _ => Ok(Reply::code(501)),
        }
    }

    fn flush(&mut self, r: &Request) {
        let ts = r.header("rtp-info").split(';').find_map(|p| p.trim().strip_prefix("rtptime=")?.parse().ok());
        if let Some(s) = &self.session {
            self.core.player.flush_to(s.id, ts);
            (self.core.changed)();
        }
    }

    fn timing(&self, sock: UdpSocket, port: u16) {
        let (peer, clocks, stop) = (SocketAddr::new(self.peer.ip(), port), self.core.player.clocks.clone(), self.stream.clone());
        std::thread::spawn(move || clock::run_ntp(sock, peer, clocks, stop));
    }

    fn set_parameter(&mut self, r: &Request) -> Res<Reply> {
        let Some(s) = self.session.clone() else { return Ok(Reply::ok()) };
        let kind = r.header("content-type").to_ascii_lowercase();
        if kind.starts_with("image/") {
            let small = kind.starts_with("image/jpeg") || kind.starts_with("image/png");
            s.track.lock().unwrap().cover =
                (small && !r.body.is_empty() && r.body.len() < 400_000).then(|| format!("data:{kind};base64,{}", B64.encode(&r.body)));
        } else if kind == "application/x-dmap-tagged" {
            let (mut title, mut artist, mut album, mut duration) = Default::default();
            dmap(&r.body, 0, &mut |tag, v| match tag {
                b"minm" => title = String::from_utf8_lossy(v).into_owned(),
                b"asar" => artist = String::from_utf8_lossy(v).into_owned(),
                b"asal" => album = String::from_utf8_lossy(v).into_owned(),
                b"astm" if v.len() == 4 => duration = u32::from_be_bytes(v.try_into().unwrap()) as f64 / 1000.0,
                _ => {}
            });
            let mut t = s.track.lock().unwrap();
            if (&t.title, &t.artist) != (&title, &artist) {
                *t = Track { title, artist, album, duration, ..Default::default() };
            }
        } else {
            for line in String::from_utf8_lossy(&r.body).lines() {
                if let Some(v) = line.strip_prefix("volume:") {
                    let db: f32 = v.trim().parse().map_err(|_| "неверная громкость")?;
                    if !(-144.0..=0.0).contains(&db) {
                        return Err("неверная громкость".into());
                    }
                    self.core.station.set(db);
                } else if let Some(v) = line.strip_prefix("progress:") {
                    let p: Vec<u32> = v.trim().split('/').filter_map(|x| x.trim().parse().ok()).collect();
                    if let [start, cur, end] = p[..] {
                        let sec = |a: u32| a.wrapping_sub(start) as i32 as f64 / 44100.0;
                        let mut t = s.track.lock().unwrap();
                        t.position = Some((sec(cur).max(0.0), clock::now()));
                        if sec(end) > 0.0 {
                            t.duration = sec(end);
                        }
                    }
                }
            }
        }
        (self.core.changed)();
        Ok(Reply::ok())
    }

    fn get_parameter(&self, r: &Request) -> Reply {
        if !r.body.is_empty() && !String::from_utf8_lossy(&r.body).contains("volume") {
            return Reply::ok();
        }
        Reply::body("text/parameters", format!("volume: {:.6}\r\n", self.core.station.volume()).into_bytes())
    }

    /// Приём RTP по UDP с дозапросом потерянных пакетов.
    fn udp(&self, s: &Session, wire: Wire, control_port: Option<u16>) -> Res<(u16, u16)> {
        let bind = || UdpSocket::bind("0.0.0.0:0").map_err(|e| e.to_string());
        let (data, control) = (bind()?, bind()?);
        let ports = (data.local_addr().map_err(|e| e.to_string())?.port(), control.local_addr().map_err(|e| e.to_string())?.port());
        let gaps = Arc::new(Gaps {
            last: Mutex::new(None),
            socket: control.try_clone().map_err(|e| e.to_string())?,
            target: Mutex::new(control_port.map(|p| SocketAddr::new(self.peer.ip(), p))),
        });
        // iTunes и iOS закладывают ещё 250 мс сверх объявленной задержки.
        let extra = if self.crypt.is_some() { 11025 } else { 0 };
        for (sock, is_control) in [(data, false), (control, true)] {
            let (player, stop, wire, gaps, peer, id) = (self.core.player.clone(), self.stream.clone(), wire.clone(), gaps.clone(), self.peer.ip(), s.id);
            let core = self.core.clone();
            let _ = sock.set_read_timeout(Some(Duration::from_millis(500)));
            std::thread::spawn(move || {
                let mut b = [0; 4096];
                while !stop.load(Ordering::Relaxed) {
                    let Ok((n, from)) = sock.recv_from(&mut b) else { continue };
                    if unmap(from.ip()) != peer || n < 12 {
                        continue;
                    }
                    let p = &b[..n];
                    match p[1] & 0x7f {
                        0x54 if n >= 20 => {
                            gaps.target.lock().unwrap().get_or_insert(from);
                            let rtp = be32(&p[4..]).wrapping_sub(extra);
                            let was = player.playing();
                            player.sync(id, rtp, clock::ntp_to_ns(&p[8..16]), NTP);
                            if !was {
                                (core.changed)();
                            }
                        }
                        0x57 if n >= 28 => {
                            gaps.target.lock().unwrap().get_or_insert(from);
                            let id_clock = u64::from_be_bytes(p[20..28].try_into().unwrap());
                            let ns = u64::from_be_bytes(p[8..16].try_into().unwrap()) as i64;
                            let was = player.playing();
                            player.sync(id, be32(&p[4..]).wrapping_sub(11025), ns, id_clock);
                            if !was {
                                (core.changed)();
                            }
                        }
                        0x56 if is_control && n > 16 => {
                            if let Some((seq, ts, data)) = wire.unpack(&p[4..]) {
                                player.push(id, seq as u32, ts, data);
                            }
                        }
                        0x60 => {
                            if let Some((seq, ts, data)) = wire.unpack(p) {
                                gaps.seen(seq);
                                player.push(id, seq as u32, ts, data);
                            }
                        }
                        _ => {}
                    }
                }
            });
        }
        Ok(ports)
    }

    // -------------------------------------------------------------- AirPlay 2

    fn info(&self) -> Reply {
        let i = &self.core.identity;
        let s = |v: &str| Value::String(v.into());
        Reply::plist(dict([
            ("audioLatencies", Value::Array(vec![dict([
                ("audioType", s("default")),
                ("inputLatencyMicros", Value::from(0u64)),
                ("outputLatencyMicros", Value::from(200_000u64)),
                ("type", Value::from(103u64)),
            ])])),
            ("deviceID", s(&i.device_id())),
            ("features", Value::from(FEATURES)),
            ("initialVolume", Value::Real(self.core.station.volume() as f64)),
            ("model", s(i.model)),
            ("name", s(&i.name)),
            ("pi", s(&i.uuid)),
            ("psi", s(&i.uuid)),
            ("pk", Value::Data(i.key.verifying_key().to_bytes().to_vec())),
            ("protocolVersion", s("1.1")),
            ("sdk", s("AirPlay;2.0.4")),
            ("sourceVersion", s("366.0")),
            ("statusFlags", Value::from(4u64)),
        ]))
    }

    fn tlv(t: Tlv) -> Reply {
        Reply::body("application/octet-stream", t.encode())
    }

    fn pair_setup(&mut self, body: &[u8]) -> Res<Reply> {
        let t = Tlv::parse(body).ok_or("сопряжение: неверный TLV")?;
        match t.byte(6) {
            1 => {
                let srp = Srp::new(PIN);
                let out = Tlv::default().with(6, [2]).with(2, srp.salt).with(3, srp.public.clone());
                self.srp = Some(srp);
                self.verify = None;
                // Флаг 0x10 — временное сопряжение: ключ живёт одно соединение.
                self.srp_key = vec![t.get(19).first().map_or(0, |f| f & 0x10)];
                Ok(Self::tlv(out))
            }
            3 => {
                let srp = self.srp.take().ok_or("сопряжение не начато")?;
                let Some((key, proof)) = srp.verify(t.get(3), t.get(4)) else {
                    return Ok(Self::tlv(Tlv::default().with(6, [4]).with(7, [2])));
                };
                if self.srp_key == [0x10] {
                    self.pending = Some(key.clone());
                }
                self.srp_key = key;
                Ok(Self::tlv(Tlv::default().with(6, [4]).with(4, proof)))
            }
            5 if self.srp_key.len() == 64 => {
                let k = &self.srp_key;
                let enc = crypto::hkdf(k, "Pair-Setup-Encrypt-Salt", "Pair-Setup-Encrypt-Info");
                let data = crypto::open(&enc, b"PS-Msg05", t.get(5), &[]).ok_or("сопряжение не расшифровано")?;
                let d = Tlv::parse(&data).ok_or("сопряжение: неверный TLV")?;
                let x = crypto::hkdf(k, "Pair-Setup-Controller-Sign-Salt", "Pair-Setup-Controller-Sign-Info");
                check(d.get(3), &[&x, d.get(1), d.get(3)].concat(), d.get(10))?;
                self.remember(d.get(1), d.get(3))?;
                let i = &self.core.identity;
                let (id, pk) = (i.device_id(), i.key.verifying_key().to_bytes());
                let x = crypto::hkdf(k, "Pair-Setup-Accessory-Sign-Salt", "Pair-Setup-Accessory-Sign-Info");
                let sig = i.key.sign(&[&x, id.as_bytes(), &pk].concat());
                let inner = Tlv::default().with(1, id.into_bytes()).with(3, pk).with(10, sig.to_bytes()).encode();
                Ok(Self::tlv(Tlv::default().with(6, [6]).with(5, crypto::seal(&enc, b"PS-Msg06", &inner, &[]))))
            }
            _ => Err("неожиданный шаг сопряжения".into()),
        }
    }

    fn pair_verify(&mut self, body: &[u8]) -> Res<Reply> {
        let t = Tlv::parse(body).ok_or("проверка: неверный TLV")?;
        match t.byte(6) {
            1 => {
                let theirs: [u8; 32] = t.get(3).try_into().map_err(|_| "проверка: неверный ключ")?;
                let secret = x25519_dalek::StaticSecret::from(crypto::random::<32>());
                let ours = x25519_dalek::PublicKey::from(&secret).to_bytes();
                let shared = secret.diffie_hellman(&theirs.into()).to_bytes();
                let enc = crypto::hkdf(&shared, "Pair-Verify-Encrypt-Salt", "Pair-Verify-Encrypt-Info");
                let i = &self.core.identity;
                let id = i.device_id();
                let sig = i.key.sign(&[&ours, id.as_bytes(), &theirs].concat());
                let inner = Tlv::default().with(1, id.into_bytes()).with(10, sig.to_bytes()).encode();
                self.verify = Some((shared, theirs, ours));
                Ok(Self::tlv(Tlv::default().with(6, [2]).with(3, ours).with(5, crypto::seal(&enc, b"PV-Msg02", &inner, &[]))))
            }
            3 => {
                let (shared, theirs, ours) = self.verify.take().ok_or("проверка не начата")?;
                let enc = crypto::hkdf(&shared, "Pair-Verify-Encrypt-Salt", "Pair-Verify-Encrypt-Info");
                let known = crypto::open(&enc, b"PV-Msg03", t.get(5), &[]).and_then(|d| Tlv::parse(&d)).and_then(|d| {
                    let key = self.known(d.get(1))?;
                    check(&key, &[&theirs, d.get(1), &ours].concat(), d.get(10)).ok()
                });
                if known.is_none() {
                    return Ok(Self::tlv(Tlv::default().with(6, [4]).with(7, [2])));
                }
                self.pending = Some(shared.to_vec());
                Ok(Self::tlv(Tlv::default().with(6, [4])))
            }
            _ => Err("неожиданный шаг проверки".into()),
        }
    }

    fn pairings(&self) -> PathBuf {
        self.core.identity.dir.join("pairings.json")
    }
    fn load_pairings(&self) -> HashMap<String, String> {
        std::fs::read(self.pairings()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
    }
    fn known(&self, id: &[u8]) -> Option<Vec<u8>> {
        B64.decode(self.load_pairings().get(&B64.encode(id))?).ok()
    }
    fn remember(&self, id: &[u8], key: &[u8]) -> Res<()> {
        let mut all = self.load_pairings();
        if all.len() >= 32 {
            all.clear();
        }
        all.insert(B64.encode(id), B64.encode(key));
        let tmp = self.pairings().with_extension("tmp");
        std::fs::write(&tmp, serde_json::to_vec(&all).unwrap()).and_then(|()| std::fs::rename(&tmp, self.pairings())).map_err(|e| e.to_string())
    }

    fn modern(&mut self, r: &Request, path: &str) -> Res<Reply> {
        let player = self.core.player.clone();
        let body = || -> Res<Value> { Value::from_reader(std::io::Cursor::new(&r.body)).map_err(|e| format!("plist: {e}")) };
        let id = self.session.as_ref().map_or(0, |s| s.id);
        match r.method.as_str() {
            "SETUP" => return self.setup(r, body()?),
            "RECORD" => {}
            "SETPEERS" | "SETPEERSX" => {
                let mut peers = vec![self.peer.ip()];
                addresses(&body()?, 0, &mut peers);
                if let (Some(p), true) = (&self.core.ptp, self.session.is_some()) {
                    p.set_peers(peers);
                }
            }
            "SETRATEANCHORTIME" => {
                let v = body()?;
                let v = v.as_dictionary().ok_or("нет параметров")?;
                if number(v.get("rate")).unwrap_or(0) == 0 {
                    player.pause(id);
                } else {
                    let rtp = number(v.get("rtpTime")).ok_or("нет rtpTime")? as u32;
                    let sec = number(v.get("networkTimeSecs")).ok_or("нет времени")? as i64;
                    let frac = number(v.get("networkTimeFrac")).unwrap_or(0);
                    if let Some(c) = number(v.get("networkTimeTimelineID")) {
                        self.clock = c;
                    }
                    let ns = sec.wrapping_mul(1_000_000_000).wrapping_add(((frac as u128 * 1_000_000_000) >> 64) as i64);
                    player.anchor(id, rtp, ns, self.clock);
                }
                (self.core.changed)();
            }
            "FLUSHBUFFERED" => {
                let v = body()?;
                let v = v.as_dictionary().ok_or("нет параметров")?;
                let seq = |k| number(v.get(k)).map(|n| n as u32 & 0xff_ffff);
                player.flush_seq(id, seq("flushFromSeq"), seq("flushUntilSeq").ok_or("нет flushUntilSeq")?);
            }
            "FLUSH" => self.flush(r),
            "TEARDOWN" => {
                let v = if r.body.is_empty() { None } else { Some(body()?) };
                if let Some(streams) = v.as_ref().and_then(Value::as_dictionary).and_then(|d| d.get("streams")) {
                    let control = |s: &Value| s.as_dictionary().is_some_and(|d| number(d.get("type")) == Some(CONTROL));
                    // Закрыли один канал управления: музыка продолжается.
                    if !streams.as_array().is_some_and(|a| !a.is_empty() && a.iter().all(control)) {
                        self.end_stream();
                        (self.core.changed)();
                    }
                } else {
                    self.release();
                }
            }
            "SET_PARAMETER" => return self.set_parameter(r),
            "GET_PARAMETER" => return Ok(self.get_parameter(r)),
            "POST" if matches!(path, "feedback" | "command" | "audioMode") => {}
            "POST" if path == "configure" => {
                let i = &self.core.identity;
                return Ok(Reply::plist(dict([
                    ("Identifier", Value::String(i.uuid.clone())),
                    ("Enable_HK_Access_Control", Value::Boolean(true)),
                    ("PublicKey", Value::Data(i.key.verifying_key().to_bytes().to_vec())),
                    ("Device_Name", Value::String(i.name.clone())),
                    ("Access_Control_Level", Value::from(0u64)),
                ])));
            }
            "POST" if path.starts_with("pair-") => return Ok(Self::tlv(Tlv::default().with(6, [2]))),
            _ => return Ok(Reply::code(501)),
        }
        Ok(Reply::ok())
    }

    fn setup(&mut self, r: &Request, v: Value) -> Res<Reply> {
        let v = v.as_dictionary().ok_or("нет параметров")?;
        let Some(streams) = v.get("streams").and_then(Value::as_array) else {
            let protocol = v.get("timingProtocol").and_then(Value::as_string).unwrap_or("PTP");
            if v.get("isRemoteControlOnly").and_then(Value::as_boolean) == Some(true) && self.session.is_none() {
                // Только пульт: у того, кто сейчас играет, колонку не отбираем.
                let events = Events::listen(self.peer.ip(), &self.secret, self.control.clone()).map_err(|e| e.to_string())?;
                let port = events.port;
                self.control_events = Some(events);
                return Ok(Reply::plist(dict([("eventPort", Value::from(port as u64)), ("timingPort", Value::from(0u64))])));
            }
            let s = self.claim(r)?;
            self.end_stream();
            let events = Events::listen(self.peer.ip(), &self.secret, s.stop.clone()).map_err(|e| e.to_string())?;
            *events.group.lock().unwrap() = v.get("groupUUID").and_then(Value::as_string).unwrap_or("").into();
            let port = events.port;
            *s.events.lock().unwrap() = Some(events);
            let mut timing_port = 0;
            if protocol == "NTP" {
                let sock = UdpSocket::bind("0.0.0.0:0").map_err(|e| e.to_string())?;
                timing_port = sock.local_addr().map_err(|e| e.to_string())?.port();
                if let Some(p) = number(v.get("timingPort")) {
                    self.timing(sock, p as u16);
                }
            } else if let Some(p) = &self.core.ptp {
                p.set_peers(vec![self.peer.ip()]);
            }
            return Ok(Reply::plist(dict([
                ("eventPort", Value::from(port as u64)),
                ("timingPort", Value::from(timing_port as u64)),
                ("timingPeerInfo", dict([
                    ("Addresses", Value::Array(vec![Value::String(self.local.to_string())])),
                    ("ID", Value::String(self.core.identity.uuid.clone())),
                ])),
            ])));
        };
        let st = streams.first().and_then(Value::as_dictionary).ok_or("нет потока")?;
        let kind = number(st.get("type")).unwrap_or(0);
        if kind == CONTROL {
            let l = TcpListener::bind("0.0.0.0:0").map_err(|e| e.to_string())?;
            let port = l.local_addr().map_err(|e| e.to_string())?.port();
            let (stop, peer) = (self.control.clone(), self.peer.ip());
            std::thread::spawn(move || drain(l, peer, &stop));
            return Ok(Reply::plist(dict([("streams", Value::Array(vec![dict([
                ("type", Value::from(kind)),
                ("streamID", Value::from(1u64)),
                ("dataPort", Value::from(port as u64)),
            ])]))])));
        }
        let s = self.session.clone().ok_or("сеанс не открыт")?;
        let format = number(st.get("audioFormat")).unwrap_or(0);
        let key: [u8; 32] = st.get("shk").and_then(Value::as_data).and_then(|k| k.try_into().ok()).ok_or("нет ключа потока")?;
        let codec = match (kind, format) {
            (_, f) if f == 1 << 18 => Format::alac_default(),
            (_, f) if f == 1 << 22 => Format::Aac { rate: 44100 },
            (_, f) if f == 1 << 24 => Format::Aac { rate: 48000 },
            (96, f) if f == 1 << 11 => Format::Pcm { rate: 44100 },
            (96, f) if f == 1 << 15 => Format::Pcm { rate: 48000 },
            // Старые отправители обычного потока формат не называют.
            (96, 0) => Format::alac_default(),
            _ => {
                eprintln!("airplay: формат {format:#x} потока {kind} не поддерживается");
                return Ok(Reply::code(415));
            }
        };
        let (data, control) = match kind {
            96 => {
                self.core.player.open(s.id, codec);
                self.udp(&s, Wire::Modern(key), number(st.get("controlPort")).map(|p| p as u16))?
            }
            103 => {
                let l = TcpListener::bind("0.0.0.0:0").map_err(|e| e.to_string())?;
                let port = l.local_addr().map_err(|e| e.to_string())?.port();
                self.core.player.open(s.id, codec);
                let (player, stop, peer, id) = (self.core.player.clone(), self.stream.clone(), self.peer.ip(), s.id);
                std::thread::spawn(move || {
                    if let Err(e) = buffered(l, peer, key, &player, id, &stop)
                        && !stop.load(Ordering::Relaxed)
                    {
                        eprintln!("airplay: поток: {e}");
                    }
                });
                (port, 0)
            }
            _ => return Ok(Reply::code(415)),
        };
        Ok(Reply::plist(dict([("streams", Value::Array(vec![dict([
            ("type", Value::from(kind)),
            ("dataPort", Value::from(data as u64)),
            ("controlPort", Value::from(control as u64)),
            ("audioBufferSize", Value::from(8u64 << 20)),
        ])]))])))
    }
}

impl Drop for Conn {
    fn drop(&mut self) {
        self.control.store(true, Ordering::Relaxed);
        self.release();
    }
}

struct Gaps {
    last: Mutex<Option<u16>>,
    socket: UdpSocket,
    target: Mutex<Option<SocketAddr>>,
}

impl Gaps {
    fn seen(&self, seq: u16) {
        let mut last = self.last.lock().unwrap();
        if let Some(l) = *last {
            let missing = seq.wrapping_sub(l) as i16 - 1;
            if missing < 0 {
                return;
            }
            if (1..=64).contains(&missing)
                && let Some(t) = *self.target.lock().unwrap()
            {
                let mut b = [0x80, 0xd5, 0, 1, 0, 0, 0, 0];
                b[4..6].copy_from_slice(&l.wrapping_add(1).to_be_bytes());
                b[6..].copy_from_slice(&(missing as u16).to_be_bytes());
                let _ = self.socket.send_to(&b, t);
            }
        }
        *last = Some(seq);
    }
}

fn be32(b: &[u8]) -> u32 {
    u32::from_be_bytes(b[..4].try_into().unwrap())
}

#[derive(Clone)]
enum Wire {
    Classic(Option<([u8; 16], [u8; 16])>),
    Modern([u8; 32]),
}

impl Wire {
    fn unpack(&self, p: &[u8]) -> Option<(u16, u32, Vec<u8>)> {
        if p.len() < 13 || p[0] >> 6 != 2 {
            return None;
        }
        let (seq, ts) = (u16::from_be_bytes([p[2], p[3]]), be32(&p[4..]));
        let data = match self {
            Self::Classic(aes) => {
                let mut d = p[12..].to_vec();
                if let Some((k, iv)) = aes {
                    crypto::aes_cbc_decrypt(k, iv, &mut d);
                }
                d
            }
            Self::Modern(k) => {
                let n = p.len().checked_sub(8).filter(|n| *n >= 28)?;
                crypto::open(k, &p[n..], &p[12..n], &p[4..12])?
            }
        };
        Some((seq, ts, data))
    }
}

/// Буферизованный поток AirPlay 2 по TCP.
/// Поток канала управления (MediaRemote).
const CONTROL: u64 = 130;

/// Команд через этот канал колонка не принимает, но без него отправитель бросает соединение.
fn drain(l: TcpListener, peer: IpAddr, stop: &AtomicBool) {
    let _ = l.set_nonblocking(true);
    let mut s: Option<TcpStream> = None;
    let mut b = [0; 4096];
    while !stop.load(Ordering::Relaxed) {
        match &mut s {
            None => match l.accept() {
                Ok((c, from)) if unmap(from.ip()) == peer => {
                    let _ = c.set_nonblocking(false);
                    let _ = c.set_read_timeout(Some(Duration::from_millis(500)));
                    s = Some(c);
                }
                _ => std::thread::sleep(Duration::from_millis(50)),
            },
            Some(c) => match c.read(&mut b) {
                Ok(0) => return,
                Ok(_) => {}
                Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut | std::io::ErrorKind::Interrupted) => {}
                Err(_) => return,
            },
        }
    }
}

fn buffered(l: TcpListener, peer: IpAddr, key: [u8; 32], player: &Player, id: u64, stop: &AtomicBool) -> Res<()> {
    let e = |e: std::io::Error| e.to_string();
    l.set_nonblocking(true).map_err(e)?;
    let mut s = loop {
        if stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        match l.accept() {
            Ok((s, from)) if unmap(from.ip()) == peer => break s,
            _ => std::thread::sleep(Duration::from_millis(20)),
        }
    };
    s.set_nonblocking(false).map_err(e)?;
    s.set_read_timeout(Some(Duration::from_millis(500))).map_err(e)?;
    let mut read = |b: &mut [u8]| -> Res<bool> {
        let mut got = 0;
        while got < b.len() {
            if stop.load(Ordering::Relaxed) {
                return Ok(false);
            }
            match s.read(&mut b[got..]) {
                Ok(0) => return Ok(false),
                Ok(n) => got += n,
                Err(x) if matches!(x.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
                Err(x) => return Err(x.to_string()),
            }
        }
        Ok(true)
    };
    loop {
        let mut len = [0; 2];
        if !read(&mut len)? {
            return Ok(());
        }
        let n = u16::from_be_bytes(len) as usize;
        if n < 38 {
            return Err("неверная длина пакета".into());
        }
        let mut p = vec![0; n - 2];
        if !read(&mut p)? {
            return Ok(());
        }
        let tail = p.len() - 8;
        let data = crypto::open(&key, &p[tail..], &p[12..tail], &p[4..12]).ok_or("пакет не расшифрован")?;
        let seq = be32(&p) & 0xff_ffff;
        if !player.push_wait(id, seq, be32(&p[4..]), data) {
            return Ok(());
        }
    }
}

fn check(key: &[u8], msg: &[u8], sig: &[u8]) -> Res<()> {
    let bad = |_| "подпись не сошлась".to_string();
    let key = VerifyingKey::from_bytes(key.try_into().map_err(|_| "неверный ключ")?).map_err(bad)?;
    key.verify_strict(msg, &Signature::from_slice(sig).map_err(bad)?).map_err(bad)
}

fn fairplay(b: &[u8]) -> Reply {
    let table = include_bytes!("fairplay.bin");
    match b.len() {
        16 if b[4] == 3 && b[14] < 4 => Reply::body("application/octet-stream", table[b[14] as usize * 142..][..142].to_vec()),
        164 if b[4] == 3 => {
            let head = [0x46, 0x50, 0x4c, 0x59, 3, 1, 4, 0, 0, 0, 0, 0x14];
            Reply::body("application/octet-stream", [&head, &b[144..]].concat())
        }
        _ => Reply::code(501),
    }
}

fn number(v: Option<&Value>) -> Option<u64> {
    let v = v?;
    v.as_unsigned_integer().or_else(|| v.as_signed_integer().map(|n| n as u64)).or_else(|| v.as_real().map(|n| n as u64))
}

fn addresses(v: &Value, depth: u8, out: &mut Vec<IpAddr>) {
    if depth > 6 || out.len() >= 16 {
        return;
    }
    match v {
        Value::String(s) => out.extend(s.parse::<IpAddr>().ok()),
        Value::Array(a) => a.iter().for_each(|x| addresses(x, depth + 1, out)),
        Value::Dictionary(d) => d.iter().filter(|(k, _)| k.as_str() == "Addresses").for_each(|(_, x)| addresses(x, depth + 1, out)),
        _ => {}
    }
}

fn dmap(mut b: &[u8], depth: u8, f: &mut dyn FnMut(&[u8; 4], &[u8])) {
    while b.len() >= 8 {
        let tag: &[u8; 4] = b[..4].try_into().unwrap();
        let n = be32(&b[4..]) as usize;
        let Some(v) = b.get(8..8usize.saturating_add(n)) else { return };
        if tag == b"mlit" && depth < 4 {
            dmap(v, depth + 1, f);
        } else {
            f(tag, v);
        }
        b = &b[8 + n..];
    }
}

pub fn control(core: &Core, mdns: Option<&mdns_sd::ServiceDaemon>, action: Action) -> Res<()> {
    let s = core.active.lock().unwrap().clone().ok_or("По AirPlay сейчас никто не подключён")?;
    if action == Action::Play && core.player.local_resume(s.id) {
        return Ok(());
    }
    let r = command(&s, mdns, action);
    if r.is_err() && action == Action::Pause {
        // Пульта у отправителя нет (PipeWire) или он не ответил: хотя бы замолкаем сами.
        core.player.local_pause(s.id);
        return Ok(());
    }
    r
}

fn command(s: &Session, mdns: Option<&mdns_sd::ServiceDaemon>, action: Action) -> Res<()> {
    let events = s.events.lock().unwrap().clone();
    let mut error = "это устройство не даёт управлять треками, переключите на нём самом".to_string();
    if let Some(e) = events {
        match e.send(action) {
            Ok(()) => return Ok(()),
            Err(e) => error = e,
        }
    }
    let dacp = s.dacp.lock().unwrap().clone();
    if let (Some((id, token)), Some(m)) = (dacp, mdns) {
        return crate::remote::dacp(m, s.peer, &id, &token, action);
    }
    Err(error)
}
