//! Управление отправителем: пауза и переключение с колонки.
use crate::crypto::{Channel, random};
use plist::{Dictionary, Uid, Value};
use std::{
    io::{Read, Write},
    net::{IpAddr, TcpListener, TcpStream},
    sync::{Arc, Mutex, atomic::{AtomicBool, Ordering}},
    time::Duration,
};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Action {
    Play,
    Pause,
    Next,
    Previous,
    /// Громкость 0–1 для ползунка отправителя.
    Volume(f32),
}

pub fn dict(items: impl IntoIterator<Item = (&'static str, Value)>) -> Value {
    Value::Dictionary(items.into_iter().map(|(k, v)| (k.to_owned(), v)).collect::<Dictionary>())
}

pub fn encode(v: &Value) -> Vec<u8> {
    let mut out = Vec::new();
    v.to_writer_binary(&mut out).expect("plist");
    out
}

/// Обратный шифрованный канал событий AirPlay 2.
pub struct Events {
    conn: Mutex<Option<(TcpStream, Channel, Channel, Vec<u8>)>>,
    pub group: Mutex<String>,
    pub port: u16,
}

impl Events {
    pub fn listen(peer: IpAddr, secret: &[u8], stop: Arc<AtomicBool>) -> std::io::Result<Arc<Self>> {
        let listener = TcpListener::bind("0.0.0.0:0")?;
        listener.set_nonblocking(true)?;
        let ev = Arc::new(Self { conn: Mutex::new(None), group: Mutex::default(), port: listener.local_addr()?.port() });
        let (me, secret) = (ev.clone(), secret.to_vec());
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((s, from)) if from.ip() == peer => {
                        let _ = s.set_nonblocking(false);
                        let _ = s.set_read_timeout(Some(Duration::from_secs(4)));
                        let _ = s.set_write_timeout(Some(Duration::from_secs(4)));
                        let send = Channel::new(&secret, "Events-Salt", "Events-Write-Encryption-Key");
                        let recv = Channel::new(&secret, "Events-Salt", "Events-Read-Encryption-Key");
                        *me.conn.lock().unwrap() = Some((s, send, recv, Vec::new()));
                        return;
                    }
                    _ => std::thread::sleep(Duration::from_millis(100)),
                }
            }
        });
        Ok(ev)
    }

    pub fn send(&self, action: Action) -> Result<(), String> {
        let code = match action {
            Action::Play => "0",
            Action::Pause => "1",
            Action::Next => "4",
            Action::Previous => "5",
            Action::Volume(v) => {
                let v = Value::Real(v as f64);
                return self.post(&encode(&dict([
                    ("type", Value::String("sendMediaRemoteCommand".into())),
                    ("value", Value::String("dvlc".into())),
                    ("volume", v.clone()),
                    ("params", dict([("volume", v)])),
                ])));
            }
        };
        let group = self.group.lock().unwrap().clone();
        self.post(&command(code, &group))
    }

    fn post(&self, body: &[u8]) -> Result<(), String> {
        let mut guard = self.conn.lock().unwrap();
        let (stream, send, recv, raw) = guard.as_mut().ok_or("отправитель не открыл канал управления")?;
        let mut msg = format!(
            "POST /command RTSP/1.0\r\nContent-Length: {}\r\nContent-Type: application/x-apple-binary-plist\r\n\r\n",
            body.len()
        )
        .into_bytes();
        msg.extend_from_slice(body);
        let result = (|| -> Result<bool, String> {
            stream.write_all(&send.encrypt(&msg)).map_err(|e| e.to_string())?;
            let mut text = Vec::new();
            let mut buf = [0; 2048];
            loop {
                while let Some(p) = recv.decrypt(raw)? {
                    text.extend(p);
                }
                let s = String::from_utf8_lossy(&text);
                if let Some((head, rest)) = s.split_once("\r\n\r\n") {
                    let len = head
                        .lines()
                        .filter_map(|l| l.split_once(':'))
                        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                        .and_then(|(_, v)| v.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    if rest.len() >= len {
                        return Ok(head.split_whitespace().nth(1).is_some_and(|c| c.starts_with('2')));
                    }
                }
                let n = stream.read(&mut buf).map_err(|e| e.to_string())?;
                if n == 0 || text.len() > 65536 {
                    return Err("канал управления закрыт".into());
                }
                raw.extend_from_slice(&buf[..n]);
            }
        })();
        match result {
            Ok(true) => Ok(()),
            Ok(false) => Err("отправитель отклонил команду".into()),
            Err(e) => {
                *guard = None;
                Err(e)
            }
        }
    }
}

fn command(code: &str, group: &str) -> Vec<u8> {
    let uid = |n| Value::Uid(Uid::new(n));
    let text = |s: &str| Value::String(s.into());
    let archive = encode(&dict([
        ("$version", Value::from(100_000u64)),
        ("$archiver", text("NSKeyedArchiver")),
        ("$top", dict([("root", uid(1))])),
        (
            "$objects",
            Value::Array(vec![
                text("$null"),
                dict([("NS.objects", Value::Array(vec![uid(2)])), ("$class", uid(3))]),
                text(group),
                dict([
                    ("$classname", text("NSMutableArray")),
                    ("$classes", Value::Array(vec![text("NSMutableArray"), text("NSArray"), text("NSObject")])),
                ]),
            ]),
        ),
    ]));
    encode(&dict([
        ("type", text("sendMediaRemoteCommand")),
        ("modernMediaRemoteCommand", text(code)),
        (
            "params",
            dict([
                ("kMRMediaRemoteOptionSendOptionsNumber", Value::from(0u64)),
                ("kMRMediaRemoteOptionCommandID", text(&uuid(random()))),
                ("kMRMediaRemoteOptionIsRedirectingCommand", Value::Boolean(true)),
                ("kMRMediaRemoteOptionDestinationDeviceUIDs", Value::Data(archive)),
            ]),
        ),
    ]))
}

pub fn uuid(mut b: [u8; 16]) -> String {
    b[6] = b[6] & 15 | 0x40;
    b[8] = b[8] & 0x3f | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..])
}

/// DACP: пульт, который отправитель AirPlay 1 объявляет в сети.
pub fn dacp(mdns: &mdns_sd::ServiceDaemon, peer: IpAddr, id: &str, token: &str, action: Action) -> Result<(), String> {
    let port = find(mdns, id).ok_or("отправитель не принимает команды")?;
    let volume;
    let command = match action {
        Action::Volume(v) => {
            volume = format!("setproperty?dmcp.device-volume={:.6}", crate::station::db(v));
            volume.as_str()
        }
        Action::Play => "play",
        Action::Pause => "pause",
        Action::Next => "nextitem",
        Action::Previous => "previtem",
    };
    let run = || -> std::io::Result<String> {
        let mut s = TcpStream::connect_timeout(&(peer, port).into(), Duration::from_secs(2))?;
        s.set_read_timeout(Some(Duration::from_secs(3)))?;
        write!(s, "GET /ctrl-int/1/{command} HTTP/1.1\r\nHost: {peer}:{port}\r\nActive-Remote: {token}\r\nConnection: close\r\n\r\n")?;
        let mut b = [0; 64];
        let n = s.read(&mut b)?;
        Ok(String::from_utf8_lossy(&b[..n]).into_owned())
    };
    match run() {
        Ok(r) if r.split_whitespace().nth(1).is_some_and(|c| c.starts_with('2')) => Ok(()),
        Ok(_) => Err("отправитель отклонил команду".into()),
        Err(e) => Err(format!("пульт отправителя: {e}")),
    }
}

fn find(mdns: &mdns_sd::ServiceDaemon, id: &str) -> Option<u16> {
    let kind = "_dacp._tcp.local.";
    let rx = mdns.browse(kind).ok()?;
    let want = format!("itunes_ctrl_{}", id.to_lowercase());
    let end = std::time::Instant::now() + Duration::from_secs(1);
    let mut port = None;
    while let Ok(ev) = rx.recv_timeout(end.saturating_duration_since(std::time::Instant::now())) {
        if let mdns_sd::ServiceEvent::ServiceResolved(i) = ev
            && i.get_fullname().to_lowercase().starts_with(&want)
        {
            port = Some(i.get_port());
            break;
        }
    }
    let _ = mdns.stop_browse(kind);
    port
}
