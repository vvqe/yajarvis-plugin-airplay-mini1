//! Громкость: ползунок отправителя меняет либо только музыку, либо всю колонку.
//!
//! Общая громкость Станции — регулятор ALSA `Master` (0–255, шкала линейна в дБ). Алиса чужую запись
//! в него не замечает, поэтому ей отдельно отправляется тихая команда «громкость N» (канал 9875).
//! Она понимает только целые уровни 1–10, остаток между ними добирается усилением самого потока.
//! Свой уровень Алиса присылает на порт 9921, оттуда изменения идут обратно отправителю.
use crate::audio::Player;
use std::{
    io::{Read, Write},
    net::TcpStream,
    path::PathBuf,
    process::Command,
    sync::{Arc, Condvar, Mutex, OnceLock, atomic::{AtomicBool, Ordering}},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// Дополнительные библиотеки 32-битного ALSA на Станции Мини 1 (как в ядре YaJarvis).
pub const HELPER_LD: &str = "/system/vendor/quasar/libs";
const MASTER_LD: &str = "/system/vendor/quasar/libs:/system/vendor/quasar/lib:/system/vendor/lib:/usr/lib";

/// Путь к `mini1-pcm` из ядра YaJarvis. Ищем так же, как ядро: рядом с данными
/// плагина и в родительских каталогах (`/data/opt/jarvisd/mini1-pcm`).
pub fn mini1_helper() -> Option<PathBuf> {
    static HELPER: OnceLock<Option<PathBuf>> = OnceLock::new();
    HELPER
        .get_or_init(|| {
            let cwd = std::env::current_dir().ok()?;
            std::iter::once(cwd.join("mini1-pcm"))
                .chain(cwd.ancestors().skip(1).map(|dir| dir.join("mini1-pcm")))
                .chain([PathBuf::from("/data/opt/jarvisd/mini1-pcm")])
                .find(|path| path.is_file())
        })
        .clone()
}

/// Ползунок AirPlay: −30…0 дБ, −144 — без звука.
fn unit(db: f32) -> f32 {
    (1.0 + db / 30.0).clamp(0.0, 1.0)
}
pub fn db(unit: f32) -> f32 {
    (unit.clamp(0.0, 1.0) - 1.0) * 30.0
}

/// Доля громкости → уровень Алисы и остаток усиления в дБ.
fn split(unit: f32, range_db: f32) -> (u8, f32) {
    let level = (unit * 10.0 - 0.05).ceil().clamp(1.0, 10.0);
    (level as u8, ((unit - level / 10.0) * range_db).min(0.0))
}

struct State {
    whole: bool,
    active: bool,
    unit: f32,
    level: u8,
    want: Option<f32>,
    /// Уровень ещё не сообщён Алисе.
    untold: Option<Instant>,
    /// До этого времени сообщения Алисы — отголосок наших же команд.
    echo_until: Instant,
    /// Первая громкость отправителя после подключения не меняет громкость колонки.
    keep_until: Instant,
    greet: Option<Instant>,
    alice: Option<f32>,
    event: bool,
}

type Report = Box<dyn Fn(f32) + Send + Sync>;

pub struct Station {
    st: Mutex<State>,
    cv: Condvar,
    player: Arc<Player>,
    connected: AtomicBool,
    range: OnceLock<f32>,
    /// Сообщает отправителю новую громкость.
    pub report: OnceLock<Report>,
}

impl Station {
    pub fn new(player: Arc<Player>, whole: bool) -> Arc<Self> {
        let now = Instant::now();
        Arc::new(Self {
            st: Mutex::new(State {
                whole, active: false, unit: 0.5, level: 0, want: None, untold: None, echo_until: now, keep_until: now, greet: None, alice: None,
                event: false,
            }),
            cv: Condvar::new(),
            player,
            connected: AtomicBool::new(false),
            range: OnceLock::new(),
            report: OnceLock::new(),
        })
    }

    /// Потоки регулятора. Без регулятора `Master` остаётся режим «только музыка».
    pub fn start(self: &Arc<Self>) {
        let Some((raw, range)) = master() else {
            eprintln!("airplay: регулятор Master не найден, громкость меняется только у музыки");
            return;
        };
        let _ = self.range.set(range);
        let mut st = self.st.lock().unwrap();
        st.unit = raw as f32 / 255.0;
        st.level = (st.unit * 10.0).round() as u8;
        drop(st);
        let me = self.clone();
        std::thread::spawn(move || me.listen());
        let me = self.clone();
        std::thread::spawn(move || me.work());
    }

    fn whole(&self, st: &State) -> bool {
        st.whole && self.range.get().is_some()
    }

    pub fn configure(&self, whole: bool) {
        let mut st = self.st.lock().unwrap();
        if st.whole != whole {
            st.whole = whole;
            if self.whole(&st) {
                self.player.set_volume(0.0);
            } else {
                self.player.set_volume(db(st.unit));
            }
        }
    }

    /// Подключился новый отправитель.
    pub fn begin(&self) {
        let mut st = self.st.lock().unwrap();
        st.active = true;
        if self.whole(&st) {
            let now = Instant::now();
            st.keep_until = now + Duration::from_secs(2);
            st.greet = Some(now + Duration::from_millis(1500));
            st.want = None;
            if let Some(p) = st.alice {
                st.unit = p / 100.0;
            }
            self.player.set_volume(0.0);
        }
    }
    pub fn end(&self) {
        self.st.lock().unwrap().active = false;
    }

    /// Громкость отправителя в дБ.
    pub fn set(&self, value: f32) {
        let mut st = self.st.lock().unwrap();
        if !self.whole(&st) || value <= -100.0 {
            // Ползунок на нуле глушит музыку, а Алису слышно по-прежнему.
            self.player.set_volume(value);
            if !self.whole(&st) {
                st.unit = unit(value);
            }
            return;
        }
        if Instant::now() < st.keep_until {
            return;
        }
        st.want = Some(unit(value));
        self.cv.notify_all();
    }

    pub fn volume(&self) -> f32 {
        db(self.st.lock().unwrap().unit)
    }

    fn work(&self) {
        let mut polled = Instant::now();
        loop {
            let mut st = self.st.lock().unwrap();
            if st.want.is_none() {
                let wait = Duration::from_millis(if st.active || st.untold.is_some() { 150 } else { 1000 });
                st = self.cv.wait_timeout(st, wait).unwrap().0;
            }
            let now = Instant::now();
            if !self.whole(&st) {
                (st.want, st.event, st.greet, st.untold) = (None, false, None, None);
                continue;
            }
            // Во время разговора Jarvis сам держит Master убавленным: дождёмся, пока вернёт.
            if st.want.is_some() && ducked() {
                drop(st);
                std::thread::sleep(Duration::from_millis(200));
                continue;
            }
            if let Some(u) = st.want.take() {
                let (level, rest) = split(u, self.range());
                let old = std::mem::replace(&mut st.level, level);
                st.unit = u;
                st.untold = Some(now);
                st.echo_until = now + Duration::from_secs(4);
                drop(st);
                // Порядок такой, чтобы на стыке уровней был короткий провал, а не всплеск.
                if level >= old {
                    self.player.set_volume(rest);
                }
                if level != old {
                    if level > old {
                        std::thread::sleep(Duration::from_millis(60));
                    }
                    set_master((level as f32 * 25.5).round() as u32);
                    if level < old {
                        std::thread::sleep(Duration::from_millis(60));
                    }
                }
                self.player.set_volume(rest);
                continue;
            }
            // Ползунок остановился: один раз сообщаем итог Алисе.
            if st.untold.is_some_and(|t| now - t > Duration::from_millis(500)) {
                st.untold = None;
                let level = st.level;
                if st.alice.is_some_and(|p| (p - level as f32 * 10.0).abs() > 1.0) {
                    st.echo_until = now + Duration::from_secs(3);
                    drop(st);
                    if let Err(e) = tell_alice(level) {
                        eprintln!("airplay: громкость Алисы: {e}");
                    }
                    continue;
                }
            }
            // Без Алисы громкость меняет сам Jarvis: следим за регулятором.
            let mut changed = None;
            if std::mem::take(&mut st.event) && now >= st.echo_until {
                changed = st.alice.map(|p| p / 100.0);
            } else if st.active && !self.connected.load(Ordering::Relaxed) && now - polled > Duration::from_secs(2) {
                polled = now;
                if !ducked()
                    && let Some((raw, _)) = master()
                    && (raw as f32 - st.level as f32 * 25.5).abs() > 1.0
                    && (raw as f32 / 255.0 - st.unit).abs() > 0.01
                {
                    changed = Some(raw as f32 / 255.0);
                }
            }
            let greet = st.greet.is_some_and(|t| now >= t);
            if let Some(u) = changed {
                st.unit = u;
                st.level = (u * 10.0).round() as u8;
                self.player.set_volume(0.0);
            }
            if greet {
                st.greet = None;
            }
            let (u, active) = (st.unit, st.active);
            drop(st);
            if active && (greet || changed.is_some())
                && let Some(r) = self.report.get()
            {
                r(u);
            }
        }
    }

    fn range(&self) -> f32 {
        self.range.get().copied().unwrap_or(51.0)
    }

    /// Уровень Алисы: порт stereo_pair присылает его сразу и при каждой смене.
    fn listen(&self) {
        loop {
            if let Ok(mut s) = TcpStream::connect(("127.0.0.1", 9921)) {
                self.connected.store(true, Ordering::Relaxed);
                let mut first = true;
                while let Some(f) = read_frame(&mut s) {
                    if let Some(p) = alice_percent(&f) {
                        let mut st = self.st.lock().unwrap();
                        let new = st.alice.replace(p) != Some(p);
                        if first {
                            st.unit = p / 100.0;
                            st.level = (p / 10.0).round() as u8;
                        } else if new {
                            st.event = true;
                        }
                        first = false;
                    }
                }
                self.connected.store(false, Ordering::Relaxed);
                self.st.lock().unwrap().alice = None;
            }
            std::thread::sleep(Duration::from_secs(5));
        }
    }
}

/// Метка Jarvis: Master временно убавлен на время разговора.
fn ducked() -> bool {
    std::path::Path::new("/tmp/jarvisd-duck-master").exists()
}

const MASTER: &str = "name=Master Playback Volume";

fn amixer(args: &[&str]) -> Option<String> {
    let out = Command::new("amixer").args(args).env("PATH", "/system/workdir/bin:/usr/bin:/bin").output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Значение регулятора 0–255 и ширина его шкалы в дБ.
/// На Мини 1 `amixer` нет, поэтому спрашиваем `mini1-pcm master` (шаги 0–32).
fn master() -> Option<(u32, f32)> {
    if let Some(helper) = mini1_helper() {
        let out = Command::new(helper).env("LD_LIBRARY_PATH", MASTER_LD).arg("master").output().ok()?;
        if !out.status.success() {
            return None;
        }
        let step = parse_helper_step(&String::from_utf8_lossy(&out.stdout))?;
        let raw = (step as f32 * 255.0 / 32.0).round() as u32;
        return Some((raw, 51.0));
    }
    parse_master(&amixer(&["cget", MASTER])?)
}

/// Последнее целое 0–32 в выводе `mini1-pcm master` (ALSA Lua может шуметь в stdout).
fn parse_helper_step(stdout: &str) -> Option<u32> {
    stdout
        .lines()
        .rev()
        .filter_map(|line| line.trim().parse::<u32>().ok())
        .find(|step| *step <= 32)
}

fn parse_master(s: &str) -> Option<(u32, f32)> {
    if !s.contains("max=255") {
        return None;
    }
    let raw = s.split(": values=").nth(1)?.split([',', '\n']).next()?.trim().parse().ok()?;
    let min = s.split("min=-").nth(1).and_then(|v| v.split("dB").next()?.parse().ok()).filter(|v| (10.0..=120.0).contains(v));
    Some((raw, min.unwrap_or(51.0)))
}

fn set_master(raw: u32) {
    if let Some(helper) = mini1_helper() {
        let step = ((raw.min(255) as f32 * 32.0 / 255.0).round() as u32).min(32);
        let ok = Command::new(helper)
            .env("LD_LIBRARY_PATH", MASTER_LD)
            .arg("master")
            .arg(step.to_string())
            .output()
            .is_ok_and(|out| out.status.success() && parse_helper_step(&String::from_utf8_lossy(&out.stdout)) == Some(step));
        if !ok {
            eprintln!("airplay: регулятор Master не изменился");
        }
        return;
    }
    if amixer(&["-q", "cset", MASTER, &raw.min(255).to_string()]).is_none() {
        eprintln!("airplay: регулятор Master не изменился");
    }
}

// ------------------------------------------------------------------ Quasar

fn varint(mut v: u64, b: &mut Vec<u8>) {
    while v >= 0x80 {
        b.push(v as u8 | 0x80);
        v >>= 7;
    }
    b.push(v as u8);
}
fn int(field: u64, v: u64, b: &mut Vec<u8>) {
    varint(field << 3, b);
    varint(v, b);
}
fn bytes(field: u64, v: &[u8], b: &mut Vec<u8>) {
    varint(field << 3 | 2, b);
    varint(v.len() as u64, b);
    b.extend_from_slice(v);
}

/// Беззвучный текстовый запрос Алисе, как если бы его сказали голосом.
fn request(text: &str) -> Vec<u8> {
    let id = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let (mut vins, mut method, mut remote, mut env) = (vec![], vec![], vec![], vec![]);
    bytes(1, format!("airplay-{id}").as_bytes(), &mut vins);
    bytes(2, serde_json::json!({"type": "text_input", "text": text}).to_string().as_bytes(), &mut vins);
    int(4, 1, &mut vins); // без голосового ответа
    int(18, 1, &mut vins); // TEXT_INPUT
    int(1, 0, &mut method); // START_REQUEST
    bytes(2, &vins, &mut method);
    bytes(7, b"AliceCapability", &mut remote);
    bytes(8, &method, &mut remote);
    bytes(252, &remote, &mut env);
    int(253, 210, &mut env);
    [&(env.len() as u32).to_le_bytes()[..], &env].concat()
}

fn tell_alice(level: u8) -> std::io::Result<()> {
    let mut s = TcpStream::connect_timeout(&([127, 0, 0, 1], 9875).into(), Duration::from_secs(1))?;
    s.set_write_timeout(Some(Duration::from_secs(1)))?;
    s.write_all(&request(&format!("громкость {level}")))?;
    // Дочитываем ответ, иначе закрытие сбросит соединение раньше, чем запрос прочтут.
    s.set_read_timeout(Some(Duration::from_millis(50)))?;
    let (end, mut b) = (Instant::now() + Duration::from_millis(250), [0; 1024]);
    while Instant::now() < end {
        if matches!(s.read(&mut b), Ok(0)) {
            break;
        }
    }
    Ok(())
}

fn read_frame(s: &mut TcpStream) -> Option<Vec<u8>> {
    let mut len = [0; 4];
    s.read_exact(&mut len).ok()?;
    let n = u32::from_le_bytes(len) as usize;
    if n == 0 || n > 256 << 10 {
        return None;
    }
    let mut b = vec![0; n];
    s.read_exact(&mut b).ok()?;
    Some(b)
}

/// Поля protobuf: (номер, байты или число). Число с плавающей точкой приходит четырьмя байтами.
fn fields(b: &[u8]) -> Vec<(u64, &[u8], u64)> {
    fn var(b: &[u8], i: &mut usize) -> Option<u64> {
        let mut v = 0;
        for shift in (0..64).step_by(7) {
            let c = *b.get(*i)?;
            *i += 1;
            v |= u64::from(c & 127) << shift;
            if c < 128 {
                return Some(v);
            }
        }
        None
    }
    let (mut out, mut i) = (vec![], 0);
    while i < b.len() {
        let Some(key) = var(b, &mut i) else { break };
        let n = match key & 7 {
            0 => {
                let Some(v) = var(b, &mut i) else { break };
                out.push((key >> 3, &b[i..i], v));
                continue;
            }
            1 => 8,
            2 => var(b, &mut i).unwrap_or(u64::MAX) as usize,
            5 => 4,
            _ => break,
        };
        let Some(v) = i.checked_add(n).and_then(|end| b.get(i..end)) else { break };
        out.push((key >> 3, v, 0));
        i += n;
    }
    out
}

/// Громкость 0–100 из сообщения stereo_pair: 252 → 1 → 11 → 6 (float, на других прошивках целое).
fn alice_percent(frame: &[u8]) -> Option<f32> {
    let sub = |b, n| fields(b).into_iter().find(|f| f.0 == n);
    let (_, raw, int) = sub(sub(sub(frame, 252)?.1, 1)?.1, 11).and_then(|f| sub(f.1, 6))?;
    let v = if raw.len() == 4 { f32::from_le_bytes(raw.try_into().ok()?) } else { int as f32 };
    (0.0..=100.0).contains(&v).then_some(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slider_is_continuous_and_matches_alice() {
        for n in 1..=10u8 {
            assert_eq!(split(n as f32 / 10.0, 51.0), (n, 0.0));
        }
        let total = |u: f32| {
            let (l, rest) = split(u, 51.0);
            (l as f32 / 10.0 - 1.0) * 51.0 + rest
        };
        for i in 1..=200 {
            let u = i as f32 / 200.0;
            assert!((total(u) - (u - 1.0) * 51.0).abs() < 0.3, "{u}: {}", total(u));
        }
        assert!((unit(-15.0) - 0.5).abs() < 1e-6 && (db(unit(-7.5)) + 7.5).abs() < 1e-4);
    }

    #[test]
    fn reads_station_messages() {
        // Настоящее сообщение Мини 2 с громкостью 10 %, серийный номер заменён.
        let mut inner = vec![0x18, 0, 0x35];
        inner.extend(10f32.to_le_bytes());
        inner.extend([0x38, 0]);
        let (mut one, mut b252, mut frame) = (vec![], vec![], vec![]);
        bytes(1, b"SERIAL", &mut one);
        bytes(11, &inner, &mut one);
        bytes(1, &one, &mut b252);
        bytes(252, &b252, &mut frame);
        int(253, 198, &mut frame);
        assert_eq!(alice_percent(&frame), Some(10.0));
        assert_eq!(alice_percent(&frame[..9]), None);
        assert_eq!(alice_percent(&[0xff; 40]), None);
        let s = "numid=190,iface=MIXER,name='Master Playback Volume'\n  ; type=INTEGER,access=rw---RW-,values=2,min=0,max=255,step=0\n  : values=26,26\n  | dBminmax-min=-51.00dB,max=0.00dB\n";
        assert_eq!(parse_master(s), Some((26, 51.0)));
        assert_eq!(parse_helper_step("ShareContextCreate\n16\nShareContextRelease\n"), Some(16));
        assert_eq!(parse_helper_step("32\n"), Some(32));
        assert_eq!(parse_helper_step("ShareContextCreate\n99\nShareContextRelease\n"), None);
        let r = request("громкость 3");
        assert_eq!(u32::from_le_bytes(r[..4].try_into().unwrap()) as usize, r.len() - 4);
        assert!(r.ends_with(&[0xe8, 0x0f, 0xd2, 0x01]));
    }
}
