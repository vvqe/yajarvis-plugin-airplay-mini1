//! AirPlay-приёмник для YaJarvis: AirPlay 1 и AirPlay 2 в одном бинарнике, без сервера и shairport.
mod audio;
mod clock;
mod crypto;
mod meter;
mod remote;
mod rtsp;
mod station;
#[cfg(test)]
mod sender;

use audio::{Player, Routed, Router, Sink};
use base64::{Engine, engine::general_purpose::STANDARD as B64};
use clock::{Clocks, Ptp};
use jarvis_plugin_sdk::{Map, Plugin, Response, Value, json, process};
use remote::Action;
use rtsp::{Core, FEATURES, Identity};
use station::Station;
use std::{
    net::TcpListener,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, atomic::{AtomicBool, Ordering}},
    time::Duration,
};
use tokio::sync::Notify;

/// Значок в списке AirPlay отправитель выбирает сам, по модели приёмника.
fn model(icon: &str) -> &'static str {
    match icon {
        "HomePod mini" => "AudioAccessory5,1",
        "HomePod" => "AudioAccessory1,1",
        _ => "YaJarvis1,1",
    }
}

#[derive(Clone, PartialEq, Debug)]
struct Config {
    name: String,
    v2: bool,
    shift_ms: i64,
    whole: bool,
    model: &'static str,
    verbose: bool,
}

impl Config {
    fn new(s: &Map<String, Value>) -> Self {
        let name: String = s.get("name").and_then(Value::as_str).unwrap_or("").chars().filter(|c| !c.is_control() && !"@.".contains(*c)).collect();
        // Имя службы mDNS не длиннее 63 байт, 13 из них занимает MAC.
        let mut name = if name.trim().is_empty() { "Яндекс Станция".to_string() } else { name.trim().to_string() };
        while name.len() > 50 {
            name.pop();
        }
        Self {
            name,
            v2: s.get("version").and_then(Value::as_str) != Some("AirPlay 1"),
            shift_ms: s.get("shift").and_then(|v| v.as_f64().or_else(|| v.as_str()?.parse().ok())).unwrap_or(0.0).clamp(-500.0, 500.0) as i64,
            whole: s.get("volume").and_then(Value::as_str) != Some("Только музыка"),
            model: model(s.get("icon").and_then(Value::as_str).unwrap_or("")),
            verbose: s.get("verbose").and_then(Value::as_bool).unwrap_or(false),
        }
    }
}

/// Ключ, UUID и MAC сохраняются: иначе отправители видят каждый раз новую колонку.
fn identity(name: &str, model: &'static str, dir: &Path) -> Identity {
    let file = dir.join("identity");
    let seed: [u8; 48] = std::fs::read(&file).ok().and_then(|b| b.try_into().ok()).unwrap_or_else(|| {
        let b = crypto::random::<48>();
        use std::os::unix::fs::OpenOptionsExt;
        let mut o = std::fs::OpenOptions::new();
        if let Err(e) = o.write(true).create(true).truncate(true).mode(0o600).open(&file).and_then(|mut f| std::io::Write::write_all(&mut f, &b)) {
            eprintln!("airplay: ключ не сохранён: {e}");
        }
        b
    });
    let mac = std::fs::read_to_string("/sys/class/net/wlan0/address")
        .ok()
        .and_then(|s| s.trim().split(':').map(|x| u8::from_str_radix(x, 16).ok()).collect::<Option<Vec<_>>>()?.try_into().ok())
        .unwrap_or_else(|| {
            let mut m: [u8; 6] = seed[32..38].try_into().unwrap();
            m[0] = m[0] & 0xfc | 2;
            m
        });
    Identity {
        name: name.into(),
        model,
        mac,
        uuid: remote::uuid(seed[32..].try_into().unwrap()),
        key: ed25519_dalek::SigningKey::from_bytes(&seed[..32].try_into().unwrap()),
        dir: dir.into(),
    }
}

fn retry<T>(what: &str, mut f: impl FnMut() -> std::io::Result<T>) -> Result<T, String> {
    let mut n = 0;
    loop {
        match f() {
            Ok(v) => return Ok(v),
            Err(e) if n >= 12 => return Err(format!("{what}: {e}")),
            Err(_) => n += 1,
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// Работающий приёмник одной версии протокола.
struct Receiver {
    core: Arc<Core>,
    mdns: Option<mdns_sd::ServiceDaemon>,
}

impl Receiver {
    fn start(c: &Config, dir: &Path, player: Arc<Player>, station: Arc<Station>, changed: Arc<Notify>, advertise: bool) -> Result<Self, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let id = identity(&c.name, c.model, dir);
        // Порт общий для обеих версий: PipeWire и другие отправители запоминают его и после
        // переключения версии стучались бы в закрытый.
        let port = 7000;
        let listener = retry(&format!("порт {port}"), || TcpListener::bind(("0.0.0.0", port)))?;
        let ptp = if c.v2 {
            let mut clock_id = [0; 8];
            clock_id[..3].copy_from_slice(&id.mac[..3]);
            clock_id[3..5].copy_from_slice(&[0xff, 0xfe]);
            clock_id[5..].copy_from_slice(&id.mac[3..]);
            Some(retry("порты PTP 319 и 320", || Ptp::start(player.clocks.clone(), clock_id, stop.clone()))?)
        } else {
            None
        };
        player.set_shift(c.shift_ms);
        let core = Arc::new(Core {
            identity: id,
            v2: c.v2,
            player,
            station,
            ptp,
            airport: crypto::AirPort::new(),
            active: Mutex::default(),
            changed: Box::new(move || changed.notify_one()),
            stop,
            verbose: c.verbose,
        });
        let mdns = if advertise { Some(announce(&core, port).map_err(|e| format!("mDNS: {e}"))?) } else { None };
        let server = core.clone();
        std::thread::spawn(move || server.serve(listener));
        eprintln!("airplay: «{}», AirPlay {}, порт {port}", c.name, if c.v2 { 2 } else { 1 });
        Ok(Self { core, mdns })
    }
    fn stop(&self) {
        if let Some(m) = &self.mdns {
            // Прощальный пакет, чтобы колонка сразу пропала из списка.
            for (kind, name) in services(&self.core) {
                if let Ok(rx) = m.unregister(&format!("{name}.{kind}")) {
                    let _ = rx.recv_timeout(Duration::from_millis(300));
                }
            }
            // Повтор уходит через 120 мс: по Wi-Fi одиночный пакет может потеряться.
            std::thread::sleep(Duration::from_millis(180));
            let _ = m.shutdown();
        }
        self.core.stop.store(true, Ordering::Relaxed);
    }
}

fn services(core: &Core) -> Vec<(&'static str, String)> {
    let i = &core.identity;
    let mac: String = i.mac.iter().map(|b| format!("{b:02X}")).collect();
    let mut v = vec![("_raop._tcp.local.", format!("{mac}@{}", i.name))];
    if core.v2 {
        v.push(("_airplay._tcp.local.", i.name.clone()));
    }
    v
}

fn announce(core: &Core, port: u16) -> Result<mdns_sd::ServiceDaemon, mdns_sd::Error> {
    let i = &core.identity;
    let daemon = mdns_sd::ServiceDaemon::new()?;
    daemon.disable_interface(mdns_sd::IfKind::IPv6)?;
    let features = format!("0x{:X},0x{:X}", FEATURES as u32, FEATURES >> 32);
    let pk: String = i.key.verifying_key().to_bytes().iter().map(|b| format!("{b:02x}")).collect();
    let id = i.device_id();
    // Своё имя узла: имя колонки уже занято её системным mDNS.
    let host = format!("yajarvis-airplay-{}.local.", id.replace(':', "").to_lowercase());
    for (kind, name) in services(core) {
        let txt: Vec<(&str, &str)> = match (kind, core.v2) {
            ("_airplay._tcp.local.", _) => vec![
                ("srcvers", "366.0"), ("deviceid", &id), ("features", &features), ("flags", "0x4"), ("model", i.model),
                ("protovers", "1.1"), ("acl", "0"), ("rsf", "0x0"), ("pi", &i.uuid), ("gid", &i.uuid), ("psi", &i.uuid),
                ("gcgl", "0"), ("igl", "0"), ("pk", &pk),
            ],
            (_, true) => vec![
                ("txtvers", "1"), ("ch", "2"), ("cn", "0,1"), ("da", "true"), ("et", "0,1"), ("md", "0,1,2"), ("sr", "44100"), ("ss", "16"),
                ("tp", "UDP"), ("vn", "65537"), ("vs", "366.0"), ("am", i.model), ("sf", "0x4"), ("ft", &features), ("pk", &pk),
            ],
            _ => vec![
                ("txtvers", "1"), ("ch", "2"), ("cn", "0,1"), ("ek", "1"), ("et", "0,1"), ("md", "0,1,2"), ("sr", "44100"), ("ss", "16"),
                ("sv", "false"), ("da", "true"), ("pw", "false"), ("tp", "UDP"), ("vn", "65537"), ("vs", "105.1"), ("am", i.model), ("sf", "0x4"),
            ],
        };
        daemon.register(mdns_sd::ServiceInfo::new(kind, &name, &host, "", port, &txt[..])?.enable_addr_auto())?;
    }
    Ok(daemon)
}

/// Роутер с IGMP snooping без опросчика забывает подписчиков mDNS, и колонка пропадает из списка.
/// Раз в 30 секунд напоминаем о подписке на 224.0.0.251 (отчёт IGMPv2).
fn igmp_keepalive(stop: Arc<AtomicBool>) {
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_RAW | libc::SOCK_CLOEXEC, libc::IPPROTO_IGMP) };
    if fd < 0 {
        return;
    }
    // Контрольная сумма: ~(0x1600 + 0xe000 + 0x00fb) с переносом.
    let packet: [u8; 8] = [0x16, 0, 0x09, 0x04, 224, 0, 0, 251];
    let mut to: libc::sockaddr_in = unsafe { std::mem::zeroed() };
    to.sin_family = libc::AF_INET as _;
    to.sin_addr.s_addr = u32::from_ne_bytes([224, 0, 0, 251]);
    let mut n = 0u32;
    while !stop.load(Ordering::Relaxed) {
        if n.is_multiple_of(60) {
            unsafe { libc::sendto(fd, packet.as_ptr().cast(), 8, 0, (&raw const to).cast(), size_of_val(&to) as _) };
        }
        n += 1;
        std::thread::sleep(Duration::from_millis(500));
    }
    unsafe { libc::close(fd) };
}

struct Shared {
    dir: PathBuf,
    player: Arc<Player>,
    station: Arc<Station>,
    changed: Arc<Notify>,
    config: Mutex<Config>,
    receiver: Mutex<Option<Receiver>>,
    error: Mutex<String>,
    /// Пульс звука для отдельного плагина подсветки `mini1-ring`.
    meter: Arc<meter::MeterHandle>,
}

impl Shared {
    /// Перезапуск приёмника; вызывается не из потока RPC.
    fn restart(&self) {
        let mut r = self.receiver.lock().unwrap();
        if let Some(old) = r.take() {
            old.stop();
        }
        let c = self.config.lock().unwrap().clone();
        match Receiver::start(&c, &self.dir, self.player.clone(), self.station.clone(), self.changed.clone(), true) {
            Ok(n) => {
                *r = Some(n);
                self.error.lock().unwrap().clear();
            }
            Err(e) => {
                eprintln!("airplay: {e}");
                *self.error.lock().unwrap() = e;
            }
        }
        drop(r);
        self.changed.notify_one();
    }

    fn control(&self, a: Action) -> Result<(), String> {
        let (core, mdns) = {
            let r = self.receiver.lock().unwrap();
            let r = r.as_ref().ok_or("Приёмник AirPlay не запущен")?;
            (r.core.clone(), r.mdns.clone())
        };
        rtsp::control(&core, mdns.as_ref(), a)
    }

    /// Освободить колонку: просим отправителя остановиться, а если он не умеет — молчим сами.
    fn silence(&self) {
        let core = self.receiver.lock().unwrap().as_ref().map(|r| r.core.clone());
        let Some(core) = core else { return };
        let Some(s) = core.active.lock().unwrap().clone() else { return };
        if !self.player.playing() {
            return;
        }
        self.player.hold(s.id);
        self.changed.notify_one();
        // Без пульта это пауза на стороне колонки. Рвать связь нельзя: PipeWire потом не подключится.
        let _ = self.control(Action::Pause);
        self.changed.notify_one();
    }

    fn state(&self) -> Value {
        let error = self.error.lock().unwrap().clone();
        let idle = json!({"playing": false, "active": false, "paused": false, "cur": null, "pos": 0.0, "status": error});
        // try_lock: приёмник может перезапускаться, а ядро ждёт ответа не дольше двух секунд.
        let Some(core) = self.receiver.try_lock().ok().and_then(|r| r.as_ref().map(|r| r.core.clone())) else { return idle };
        let Some(s) = core.active.lock().unwrap().clone() else { return idle };
        let playing = self.player.sounding();
        let t = s.track.lock().unwrap().clone();
        let mut pos = t.position.map_or(0.0, |(p, at)| if playing { p + (clock::now() - at) as f64 / 1e9 } else { p });
        if t.duration > 0.0 {
            pos = pos.min(t.duration);
        }
        let title = if t.title.is_empty() { "AirPlay".into() } else { t.title };
        let author = if t.artist.is_empty() { s.client.clone() } else { t.artist };
        let mut cur = json!({"Title": title, "Author": author, "Album": t.album, "Duration": t.duration as u64});
        if let Some(c) = &t.cover {
            cur["Art"] = json!(c);
        }
        json!({"playing": playing, "active": true, "paused": !playing, "cur": cur, "cover": t.cover, "can_next": s.remote(), "pos": pos, "status": ""})
    }
}

struct AirPlay(Arc<Shared>);

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || tx.send(f()));
    tokio::time::timeout(Duration::from_millis(1700), rx).await.ok()?.ok()
}

impl Plugin for AirPlay {
    fn request(&self, method: &str, params: Value) -> Response<'_> {
        let method = method.to_owned();
        let me = self.0.clone();
        Box::pin(async move {
            match method.as_str() {
                "volume" => {
                    me.player.set_duck(params["v"].as_f64().unwrap_or(1.0) as f32);
                    Ok(Value::Null)
                }
                "music" => {
                    let op = params["op"].as_str().unwrap_or("").to_owned();
                    let action = match op.as_str() {
                        "state" => return Ok(json!({"value": me.state(), "state": me.state()})),
                        "snapshot" => {
                            // Панель читает снимок с другими именами полей.
                            let st = me.state();
                            let mut v = st.clone();
                            v["track"] = v["cur"].take();
                            v["dur"] = v["track"]["Duration"].clone();
                            return Ok(json!({"value": v, "state": st}));
                        }
                        "stop" => {
                            let m = me.clone();
                            std::thread::spawn(move || m.silence());
                            return Ok(json!({"value": null}));
                        }
                        "pause" => Action::Pause,
                        "resume" => Action::Play,
                        "next" => Action::Next,
                        "prev" | "previous" => Action::Previous,
                        "play" => return Ok(json!({"error": "Включите музыку на телефоне и выберите колонку в списке AirPlay", "state": me.state()})),
                        _ => return Err(format!("unsupported music op: {op}")),
                    };
                    let m = me.clone();
                    let r = blocking(move || m.control(action)).await.unwrap_or(Err("Отправитель не ответил".into()));
                    // Отправитель меняет поток сам, чуть позже ответа.
                    tokio::time::sleep(Duration::from_millis(150)).await;
                    Ok(match r {
                        Ok(()) => {
                            let mut st = me.state();
                            if matches!(action, Action::Pause | Action::Play) {
                                st["playing"] = json!(action == Action::Play);
                                st["paused"] = json!(action == Action::Pause);
                            }
                            json!({"value": null, "state": st})
                        }
                        Err(e) => json!({"error": e, "state": me.state()}),
                    })
                }
                "tool" => match params["name"].as_str() {
                    Some("meter") => Ok(me.meter.sample()),
                    _ => Err("Нет такого инструмента".into()),
                },
                _ => Ok(Value::Null),
            }
        })
    }
    fn tools(&self) -> Vec<Value> {
        vec![json!({
            "type": "function",
            "name": "meter",
            "description": "Служебный инструмент для плагина подсветки mini1-ring: полосы, громкость и удары текущего потока AirPlay.",
            "parameters": {"type": "object", "properties": {}, "additionalProperties": false}
        })]
    }
    fn configure(&self, settings: Map<String, Value>) {
        let new = Config::new(&settings);
        let old = std::mem::replace(&mut *self.0.config.lock().unwrap(), new.clone());
        self.0.player.set_shift(new.shift_ms);
        self.0.station.configure(new.whole);
        if (&old.name, old.v2, old.model, old.verbose) != (&new.name, new.v2, new.model, new.verbose) {
            let me = self.0.clone();
            std::thread::spawn(move || me.restart());
        }
    }
    fn stop(&self) {
        self.0.player.quit();
        if let Some(r) = self.0.receiver.lock().unwrap().take() {
            r.stop();
        }
    }
}

/// Прогоняет порцию через ядро: эквалайзер, мультирум, Bluetooth.
fn router(host: process::HostLink, rt: tokio::runtime::Handle) -> Router {
    Box::new(move |first, pcm| {
        let v = rt.block_on(host.call("music.pcm", json!({"first": first, "pcm": B64.encode(pcm)}), Duration::from_secs(2))).ok()?;
        if v["active"] != true {
            return None;
        }
        Some(Routed {
            pcm: B64.decode(v["pcm"].as_str().unwrap_or("")).ok()?,
            paced: v["paced"] == true,
            device: v["device"].as_str().filter(|d| !d.is_empty()).map(str::to_owned),
        })
    })
}

fn realtime() {
    // Поток вывода важнее фоновых: иначе звук рвётся, когда колонка занята речью.
    let mut p: libc::sched_param = unsafe { std::mem::zeroed() };
    p.sched_priority = 30;
    unsafe { libc::sched_setscheduler(0, libc::SCHED_RR | libc::SCHED_RESET_ON_FORK, &p) };
}

fn spawn_player(player: Arc<Player>, router: Option<Router>, aplay: &str) {
    let mini1 = station::mini1_helper().map(|p| p.to_string_lossy().into_owned());
    if mini1.is_some() {
        eprintln!("airplay: вывод звука через mini1-pcm");
    }
    let sink = Sink { aplay: aplay.into(), mini1 };
    std::thread::spawn(move || {
        realtime();
        player.run(router, sink)
    });
}

/// Запуск без ядра, для проверок: `airplay --standalone 1|2 [имя] [программа вместо aplay]`.
fn standalone(args: &[String]) -> Result<(), String> {
    let mut s = Map::new();
    s.insert("version".into(), json!(format!("AirPlay {}", args.first().map_or("2", String::as_str))));
    s.insert("name".into(), json!(args.get(1).map_or("AirPlay тест", String::as_str)));
    s.insert("icon".into(), json!(std::env::var("ICON").unwrap_or_default()));
    s.insert("verbose".into(), json!(true));
    let player = Player::new(Arc::new(Clocks::default()));
    let meter = meter::MeterHandle::start();
    let m = meter.clone();
    let _ = player.on_pcm.set(Box::new(move |pcm| m.feed(pcm)));
    spawn_player(player.clone(), None, args.get(2).map_or("aplay", String::as_str));
    let advertise = std::env::var_os("NO_MDNS").is_none();
    let station = Station::new(player.clone(), false);
    let _r = Receiver::start(&Config::new(&s), Path::new("."), player, station, Arc::default(), advertise)?;
    loop {
        std::thread::park();
    }
}

fn main() -> std::io::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|a| a == "--standalone") {
        return standalone(&args[1..]).map_err(std::io::Error::other);
    }
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    rt.block_on(process::serve_rpc(|init, host| {
        let player = Player::new(Arc::new(Clocks::default()));
        let config = Config::new(&init.settings);
        let meter = meter::MeterHandle::start();
        let m = meter.clone();
        let _ = player.on_pcm.set(Box::new(move |pcm| m.feed(pcm)));
        let shared = Arc::new(Shared {
            station: Station::new(player.clone(), config.whole),
            dir: ".".into(),
            player: player.clone(),
            changed: Arc::default(),
            config: Mutex::new(config),
            receiver: Mutex::default(),
            error: Mutex::default(),
            meter,
        });
        spawn_player(player, Some(router(host.clone(), tokio::runtime::Handle::current())), "/usr/bin/aplay");
        let me = Arc::downgrade(&shared);
        let _ = shared.station.report.set(Box::new(move |v| {
            if let Some(me) = me.upgrade() {
                let r = me.control(Action::Volume(v));
                if me.config.lock().unwrap().verbose {
                    eprintln!("airplay: громкость {:.0}% отправителю: {r:?}", v * 100.0);
                }
            }
        }));
        let me = shared.changed.clone();
        let _ = shared.player.changed.set(Box::new(move || me.notify_one()));
        shared.station.start();
        std::thread::spawn(|| igmp_keepalive(Arc::default()));
        let me = shared.clone();
        std::thread::spawn(move || me.restart());
        let me = shared.clone();
        tokio::spawn(async move {
            let mut last = Value::Null;
            loop {
                // Слегка ждём: название, обложка и позиция приходят пачкой.
                me.changed.notified().await;
                tokio::time::sleep(Duration::from_millis(120)).await;
                let st = me.state();
                if st != last {
                    let _ = host.call("music.state", st.clone(), Duration::from_secs(5)).await;
                    last = st;
                }
            }
        });
        Ok(Box::new(AirPlay(shared)))
    }))
}
