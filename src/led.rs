//! Подсветка кольца Алисы (SN3236, 6 RGB-светодиодов) на Станции Мини 1.
//!
//! Кольцо в Мини 1 не имеет sysfs-светодиодов: им управляют по I2C (`/dev/i2c-0`,
//! адрес 0x3c). Пока Джарвис слушает, думает, говорит или показывает громкость,
//! кольцом распоряжается ядро — плагин в это время отступает и не пишет кадры.
//! В остальное время, пока играет AirPlay, плагин сам считает полосы и удары из
//! потока PCM и рисует радугу, спектр или спокойную волну. Если играет другая
//! музыка (Яндекс Музыка и т.п.), плагин показывает мягкую радугу по данным ядра
//! о воспроизведении. На паузе — тихое сине-фиолетовое дыхание.

use jarvis_plugin_sdk::{Map, Value, json, process::HostLink};
use std::{
    f64::consts::PI,
    io,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

pub const PIXELS: usize = 6;
pub type Pixels = [[u8; 3]; PIXELS];
type Rgb = [f64; 3];

const FRAME: Duration = Duration::from_millis(33);
const RATE: f64 = 48_000.0;
const BANDS: usize = PIXELS;
/// Полосы от баса к верхам, Гц. Шесть светодиодов — шесть полос.
const CENTERS: [f64; BANDS] = [63.0, 160.0, 400.0, 1000.0, 2500.0, 6000.0];
/// Компенсация спада энергии к верхам, дБ.
const TILT: [f64; BANDS] = [0.0, 1.0, 3.0, 5.0, 8.0, 11.0];

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum LedMode {
    #[default]
    Rainbow,
    Spectrum,
    Calm,
    Off,
}

impl LedMode {
    pub fn parse(value: &str) -> Self {
        match value.trim() {
            "Спектр" | "Spectrum" => Self::Spectrum,
            "Спокойная" | "Calm" => Self::Calm,
            "Выкл" | "Off" | "выключено" => Self::Off,
            _ => Self::Rainbow,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct LedConfig {
    pub mode: LedMode,
    /// Яркость 0.05..1.0.
    pub brightness: f64,
}

impl Default for LedConfig {
    fn default() -> Self {
        Self { mode: LedMode::Rainbow, brightness: 0.85 }
    }
}

fn number(v: Option<&Value>) -> Option<f64> {
    v.and_then(|v| v.as_f64().or_else(|| v.as_str()?.trim().parse().ok()))
}

impl LedConfig {
    pub fn from_settings(settings: &Map<String, Value>) -> Self {
        let mode = LedMode::parse(settings.get("led").and_then(Value::as_str).unwrap_or(""));
        let brightness = (number(settings.get("led_brightness")).unwrap_or(85.0).clamp(5.0, 100.0) / 100.0).clamp(0.05, 1.0);
        Self { mode, brightness }
    }
}

fn approach(current: f64, target: f64, dt: f64, tau: f64) -> f64 {
    current + (target - current) * (1.0 - (-dt / tau.max(1e-3)).exp())
}

fn clamp01(v: f64) -> f64 {
    v.clamp(0.0, 1.0)
}

/// Чистый насыщенный цвет по оттенку в градусах (0 — красный, 120 — зелёный, 240 — синий).
fn vivid(hue: f64) -> Rgb {
    let h = (hue.rem_euclid(360.0)) / 60.0;
    let x = 1.0 - (h % 2.0 - 1.0).abs();
    match h as usize {
        0 => [1.0, x, 0.0],
        1 => [x, 1.0, 0.0],
        2 => [0.0, 1.0, x],
        3 => [0.0, x, 1.0],
        4 => [x, 0.0, 1.0],
        _ => [1.0, 0.0, x],
    }
}

/// Линейная яркость → значение ШИМ светодиода (гамма 2.0).
fn to_byte(v: f64) -> u8 {
    (clamp01(v).sqrt() * 255.0).round() as u8
}

/// Текущий «слух» подсветки, снятый с потока PCM.
#[derive(Clone, Copy, Debug, Default)]
struct Feel {
    bands: [f64; BANDS],
    loud: f64,
    kick: f64,
}

/// Полосовой фильтр (биквад, постоянное усиление на центре 0 дБ).
#[derive(Clone, Copy)]
struct Biquad {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    x1: f64,
    x2: f64,
    y1: f64,
    y2: f64,
}

impl Biquad {
    fn bandpass(freq: f64, q: f64) -> Self {
        let w0 = 2.0 * PI * freq / RATE;
        let alpha = w0.sin() / (2.0 * q);
        let a0 = 1.0 + alpha;
        Self {
            b0: alpha / a0,
            b1: 0.0,
            b2: -alpha / a0,
            a1: -2.0 * w0.cos() / a0,
            a2: (1.0 - alpha) / a0,
            x1: 0.0,
            x2: 0.0,
            y1: 0.0,
            y2: 0.0,
        }
    }

    #[inline]
    fn run(&mut self, x: f64) -> f64 {
        let y = self.b0 * x + self.b1 * self.x1 + self.b2 * self.x2 - self.a1 * self.y1 - self.a2 * self.y2;
        self.x2 = self.x1;
        self.x1 = x;
        self.y2 = self.y1;
        self.y1 = y;
        y
    }
}

struct Meter {
    filters: [Biquad; BANDS],
    bands: [f64; BANDS],
    loud: f64,
    kick: f64,
    since_beat: f64,
    bass_avg: f64,
    primed: bool,
    armed: bool,
    last: Option<Instant>,
}

impl Default for Meter {
    fn default() -> Self {
        Self {
            filters: std::array::from_fn(|i| Biquad::bandpass(CENTERS[i], 1.15)),
            bands: [0.0; BANDS],
            loud: 0.0,
            kick: 0.0,
            since_beat: 1.0,
            bass_avg: -60.0,
            primed: false,
            armed: true,
            last: None,
        }
    }
}

impl Meter {
    /// Порция PCM16 LE stereo 48 кГц (то, что реально уходит в mini1-pcm).
    fn feed(&mut self, pcm: &[u8]) {
        let frames = pcm.len() / 4;
        if frames == 0 {
            return;
        }
        let mut sum2 = 0.0;
        let mut band2 = [0.0f64; BANDS];
        for frame in pcm.chunks_exact(4) {
            let l = f64::from(i16::from_le_bytes([frame[0], frame[1]])) / 32768.0;
            let r = f64::from(i16::from_le_bytes([frame[2], frame[3]])) / 32768.0;
            let x = (l + r) * 0.5;
            sum2 += x * x;
            for (b, filter) in self.filters.iter_mut().enumerate() {
                let y = filter.run(x);
                band2[b] += y * y;
            }
        }
        let dt = (frames as f64 / RATE).clamp(0.005, 0.1);
        let rms = (sum2 / frames as f64).sqrt();
        // -58 дБ … -16 дБ → 0…1.
        let loud_target = clamp01((20.0 * (rms + 1e-9).log10() + 58.0) / 42.0);
        self.loud = approach(self.loud, loud_target, dt, if loud_target > self.loud { 0.035 } else { 0.22 });

        let mut low = f64::NEG_INFINITY;
        for b in 0..BANDS {
            let brms = (band2[b] / frames as f64).sqrt();
            let db = 20.0 * (brms + 1e-9).log10() + TILT[b];
            let target = clamp01((db + 52.0) / 38.0);
            self.bands[b] = approach(self.bands[b], target, dt, if target > self.bands[b] { 0.03 } else { 0.18 });
            if b < 2 {
                low = low.max(db);
            }
        }

        self.since_beat += dt;
        if !self.primed && low.is_finite() {
            self.primed = true;
            self.bass_avg = low;
        }
        // Удар: бас резко вырос над своим средним. Пока бас не стих, второй раз
        // не срабатываем, иначе длинная нота мигала бы каждые 0.15 с.
        if self.armed && low > -42.0 && low > self.bass_avg + 4.0 && self.since_beat > 0.14 {
            self.kick = 1.0;
            self.since_beat = 0.0;
            self.armed = false;
        } else {
            self.kick *= (-dt / 0.13).exp();
            if low < -46.0 || low < self.bass_avg + 1.2 {
                self.armed = true;
            }
        }
        if low > -48.0 {
            self.bass_avg += (low - self.bass_avg) * (1.0 - (-dt / 0.9).exp());
        } else {
            self.bass_avg += (-52.0 - self.bass_avg) * (1.0 - (-dt / 1.5).exp());
        }
        self.last = Some(Instant::now());
    }

    /// Если звук перестал поступать, слух плавно гаснет, а не застывает.
    fn snapshot(&self) -> Feel {
        let decay = self.last.map_or(0.0, |t| (-t.elapsed().as_secs_f64() / 0.22).exp());
        Feel {
            bands: self.bands.map(|b| b * decay),
            loud: self.loud * decay,
            kick: self.kick * decay,
        }
    }
}

struct Anim {
    clock: f64,
    phase: f64,
    fade: f64,
}

impl Default for Anim {
    fn default() -> Self {
        Self { clock: 0.0, phase: 0.0, fade: 0.0 }
    }
}

impl Anim {
    fn render(&mut self, cfg: LedConfig, feel: &Feel, dt: f64) -> Pixels {
        self.clock += dt;
        self.fade = approach(self.fade, 1.0, dt, 0.16);
        let bright = cfg.brightness * self.fade;
        let mut cols = [[0.0f64; 3]; PIXELS];
        match cfg.mode {
            LedMode::Rainbow => {
                // Радужное колесо бежит быстрее на громком и делает рывок на ударе.
                let speed = 0.10 + 0.32 * feel.loud + 0.55 * feel.kick;
                self.phase = (self.phase + dt * speed).rem_euclid(1.0);
                let gate = clamp01(feel.loud * 5.0);
                let blink = 0.52 + 0.48 * feel.kick;
                for i in 0..PIXELS {
                    let shifted = (i + (self.phase * PIXELS as f64).floor() as usize) % PIXELS;
                    let band = feel.bands[shifted];
                    let light = clamp01((0.20 + 0.36 * feel.loud + 0.50 * band) * blink * gate);
                    let hue = self.phase * 360.0 + i as f64 * 60.0;
                    cols[i] = vivid(hue).map(|v| v * light * bright);
                }
            }
            LedMode::Spectrum => {
                let gate = clamp01(feel.loud * 5.0);
                let flash = 0.82 + 0.38 * feel.kick;
                for i in 0..PIXELS {
                    let light = clamp01(feel.bands[i].powf(1.15) * flash * gate);
                    cols[i] = vivid(i as f64 * 60.0).map(|v| v * light * bright);
                }
            }
            LedMode::Calm => {
                self.phase = (self.phase + dt * 0.055).rem_euclid(1.0);
                let breath = 0.55 + 0.45 * (0.5 + 0.5 * (self.clock * 2.0 * PI * 0.35 + self.phase * 2.0 * PI).sin());
                let gate = clamp01(0.25 + 0.75 * feel.loud);
                for i in 0..PIXELS {
                    let hue = (self.phase + i as f64 / PIXELS as f64) * 360.0;
                    let light = clamp01((0.20 + 0.25 * feel.loud + 0.12 * feel.bands[i]) * breath * gate);
                    cols[i] = vivid(hue).map(|v| v * light * bright);
                }
            }
            LedMode::Off => {}
        }
        cols.map(|c| c.map(to_byte))
    }

    /// Пауза: тихое сине-фиолетовое дыхание по кругу.
    fn paused(&mut self, cfg: LedConfig, dt: f64) -> Pixels {
        self.clock += dt;
        self.fade = approach(self.fade, 1.0, dt, 0.3);
        let breath = 0.5 + 0.5 * (self.clock * 2.0 * PI * 0.28).sin();
        let level = (0.16 + 0.22 * breath) * self.fade * cfg.brightness;
        let mut cols = [[0.0f64; 3]; PIXELS];
        for (i, col) in cols.iter_mut().enumerate() {
            let wave = 0.5 + 0.5 * (self.clock * 2.0 * PI * 0.12 - i as f64 * 2.0 * PI / PIXELS as f64).sin();
            *col = vivid(250.0 + 28.0 * wave).map(|v| v * level * (0.55 + 0.45 * wave));
        }
        cols.map(|c| c.map(to_byte))
    }

    /// Другая музыка (Яндекс Музыка и т.п.): точного спектра ядро на Мини 1 не отдаёт,
    /// поэтому мягкая радуга дышит и вспыхивает в ровном темпе, пока трек играет.
    fn external_feel(&self) -> Feel {
        let t = self.clock;
        let kick = (0.5 + 0.5 * (t * 2.0 * PI * 1.8 - PI / 2.0).sin()).powi(8);
        let swell = 0.5 + 0.5 * (t * 2.0 * PI * 0.33).sin();
        let loud = clamp01(0.42 + 0.28 * swell + 0.25 * kick);
        let mut bands = [0.0; BANDS];
        for (i, band) in bands.iter_mut().enumerate() {
            let wave = (t * 2.0 * PI * 0.45 + i as f64 * 0.9).sin().abs();
            *band = clamp01(0.30 + 0.45 * wave + 0.35 * kick * (1.0 - i as f64 * 0.08));
        }
        Feel { bands, loud, kick }
    }
}

#[cfg(target_os = "linux")]
mod ring {
    use super::*;
    use std::{
        fs::File,
        io,
        os::{fd::AsRawFd, unix::fs::FileTypeExt},
        path::Path,
    };

    const ADDRESS: u16 = 0x3c;
    const DEVICE: &str = "/dev/i2c-0";

    #[repr(C)]
    struct Msg {
        addr: u16,
        flags: u16,
        len: u16,
        buf: *mut u8,
    }

    #[repr(C)]
    struct Transfer {
        msgs: *mut Msg,
        count: u32,
    }

    fn open() -> io::Result<File> {
        let file = std::fs::OpenOptions::new().read(true).write(true).open(Path::new(DEVICE))?;
        if !file.metadata()?.file_type().is_char_device() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let fd = file.as_raw_fd();
        let mut funcs: libc::c_ulong = 0;
        // I2C_FUNCS и I2C_SLAVE, как в ядре YaJarvis (mini1.rs).
        if unsafe { libc::ioctl(fd, 0x0705, &mut funcs) } < 0
            || unsafe { libc::ioctl(fd, 0x0703, libc::c_ulong::from(ADDRESS)) } < 0
        {
            return Err(io::Error::last_os_error());
        }
        if funcs & 1 == 0 {
            return Err(io::ErrorKind::Unsupported.into());
        }
        Ok(file)
    }

    fn send(file: &File, pixels: &Pixels) -> io::Result<()> {
        write_frame(pixels, |bytes| {
            let mut msg = Msg { addr: ADDRESS, flags: 0, len: bytes.len() as u16, buf: bytes.as_mut_ptr() };
            let data = Transfer { msgs: &mut msg, count: 1 };
            // SAFETY: Msg и Transfer совпадают с UAPI Linux I2C_RDWR; буфер живёт до конца ioctl.
            match unsafe { libc::ioctl(file.as_raw_fd(), 0x0707, &data) } {
                1 => Ok(()),
                n if n < 0 => Err(io::Error::last_os_error()),
                _ => Err(io::ErrorKind::WriteZero.into()),
            }
        })
    }

    pub struct Ring {
        file: File,
        last: Option<Pixels>,
        failed: bool,
    }

    impl Ring {
        pub fn open() -> io::Result<Self> {
            let file = open()?;
            Ok(Self { file, last: None, failed: false })
        }

        pub fn paint(&mut self, pixels: Pixels) {
            if self.failed || self.last == Some(pixels) {
                return;
            }
            self.last = Some(pixels);
            if let Err(e) = send(&self.file, &pixels) {
                self.failed = true;
                eprintln!("airplay: кольцо SN3236: {e}");
            }
        }

        /// Погасить кольцо и снова разрешить запись (после ошибки I2C).
        pub fn release(&mut self) {
            self.failed = false;
            if self.last.is_some_and(|last| last != [[0; 3]; PIXELS]) {
                self.paint([[0; 3]; PIXELS]);
            }
            self.last = None;
            self.failed = false;
        }

        /// Отдать кольцо ядру, ничего не записывая поверх его кадров.
        pub fn yield_turn(&mut self) {
            self.last = None;
            self.failed = false;
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod ring {
    use super::*;
    use std::io;

    pub struct Ring;

    impl Ring {
        pub fn open() -> io::Result<Self> {
            Err(io::ErrorKind::Unsupported.into())
        }
        pub fn paint(&mut self, _: Pixels) {}
        pub fn release(&mut self) {}
        pub fn yield_turn(&mut self) {}
    }
}

use ring::Ring;

/// Контроллер SN3236 требует STOP после PWM: две отдельные транзакции.
/// Пиксели идут в порядке BGR, перед ними команда 0x01, после — защёлка 0x25 0xaa.
pub fn write_frame(pixels: &Pixels, mut transfer: impl FnMut(&mut [u8]) -> io::Result<()>) -> io::Result<()> {
    let mut pwm = [0u8; 1 + PIXELS * 3];
    pwm[0] = 0x01;
    for (out, &[r, g, b]) in pwm[1..].chunks_exact_mut(3).zip(pixels) {
        out.copy_from_slice(&[b, g, r]);
    }
    transfer(&mut pwm)?;
    transfer(&mut [0x25, 0xaa])
}

/// Плата Станции Мини 1 (YNDX-0004, axg_s420_v03): та же проверка, что в ядре YaJarvis.
fn is_mini1_board() -> bool {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_to_string("/proc/device-tree/amlogic-dt-id")
            .is_ok_and(|dt| dt.trim_end_matches(['\0', '\n', '\r']) == "axg_s420_v03")
            && crate::station::mini1_helper().is_some()
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

pub struct LedHandle {
    meter: Arc<Mutex<Meter>>,
    config: Arc<Mutex<LedConfig>>,
    dialog: Arc<AtomicBool>,
    external: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    worker: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl LedHandle {
    /// Запускает подсветку, только если это Станция Мини 1 и доступно кольцо SN3236.
    /// На других колонках и при ошибке I2C возвращает None без помех звуку.
    pub fn start(player: Arc<crate::audio::Player>, config: LedConfig, host: Option<HostLink>, rt: Option<tokio::runtime::Handle>) -> Option<Arc<Self>> {
        if !is_mini1_board() {
            return None;
        }
        let ring = match Ring::open() {
            Ok(ring) => ring,
            Err(e) => {
                eprintln!("airplay: подсветка кольца Мини 1 недоступна: {e}");
                return None;
            }
        };
        let meter = Arc::new(Mutex::new(Meter::default()));
        let config = Arc::new(Mutex::new(config));
        let dialog = Arc::new(AtomicBool::new(false));
        let external = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let state = Worker { player, meter: meter.clone(), config: config.clone(), dialog: dialog.clone(), external: external.clone(), stop: stop.clone() };
        let worker = std::thread::Builder::new().name("airplay-led".into()).spawn(move || worker(ring, state)).ok()?;
        if let (Some(host), Some(rt)) = (host, rt) {
            let (dialog, external, stop) = (dialog.clone(), external.clone(), stop.clone());
            let _ = std::thread::Builder::new().name("airplay-led-watch".into()).spawn(move || watch(host, rt, dialog, external, stop));
        }
        eprintln!("airplay: подсветка кольца Мини 1 включена");
        Some(Arc::new(Self { meter, config, dialog, external, stop, worker: Mutex::new(Some(worker)) }))
    }

    /// Анализ порции PCM (stereo S16_LE 48 кГц) из потока вывода.
    pub fn feed(&self, pcm: &[u8]) {
        if pcm.len() < 4 {
            return;
        }
        if let Ok(mut meter) = self.meter.try_lock() {
            meter.feed(pcm);
        }
    }

    pub fn set_config(&self, config: LedConfig) {
        *self.config.lock().unwrap() = config;
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(worker) = self.worker.lock().unwrap().take() {
            let _ = worker.join();
        }
    }
}

struct Worker {
    player: Arc<crate::audio::Player>,
    meter: Arc<Mutex<Meter>>,
    config: Arc<Mutex<LedConfig>>,
    dialog: Arc<AtomicBool>,
    external: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scene {
    Off,
    Yield,
    AirPlay,
    External,
    Paused,
}

fn worker(mut ring: Ring, w: Worker) {
    let mut anim = Anim::default();
    let mut last_frame = Instant::now();
    let mut last_feel = Feel::default();
    let mut scene = Scene::Off;
    loop {
        if w.stop.load(Ordering::Relaxed) {
            break;
        }
        let now = Instant::now();
        let dt = (now - last_frame).as_secs_f64().clamp(0.004, 0.1);
        last_frame = now;
        let cfg = *w.config.lock().unwrap();
        let next = if cfg.mode == LedMode::Off {
            Scene::Off
        } else if w.dialog.load(Ordering::Relaxed) {
            // Ядро сейчас рисует кольцо само: слушаю, думаю, говорю, громкость.
            Scene::Yield
        } else if w.player.playing() {
            Scene::AirPlay
        } else if w.external.load(Ordering::Relaxed) {
            Scene::External
        } else if w.player.connected() {
            Scene::Paused
        } else {
            Scene::Off
        };
        if next != scene {
            if matches!(next, Scene::Off | Scene::Yield | Scene::Paused) {
                anim.fade = 0.0;
            }
            scene = next;
        }
        match scene {
            Scene::Off => ring.release(),
            Scene::Yield => ring.yield_turn(),
            Scene::AirPlay => {
                if let Ok(meter) = w.meter.try_lock() {
                    last_feel = meter.snapshot();
                }
                ring.paint(anim.render(cfg, &last_feel, dt));
            }
            Scene::External => {
                let feel = anim.external_feel();
                ring.paint(anim.render(cfg, &feel, dt));
            }
            Scene::Paused => ring.paint(anim.paused(cfg, dt)),
        }
        let spent = now.elapsed();
        if spent < FRAME {
            std::thread::sleep(FRAME - spent);
        }
    }
    ring.release();
}

/// Следит за тем, идёт ли разговор с Джарвисом (тогда кольцо его) и играет ли
/// музыка другого источника (тогда плагин показывает радугу).
fn watch(host: HostLink, rt: tokio::runtime::Handle, dialog: Arc<AtomicBool>, external: Arc<AtomicBool>, stop: Arc<AtomicBool>) {
    let mut logged_dialog = false;
    let mut logged_spectrum = false;
    let mut next_spectrum = Instant::now();
    while !stop.load(Ordering::Relaxed) {
        match rt.block_on(host.call("dialog.active", json!({}), Duration::from_millis(250))) {
            Ok(v) => {
                dialog.store(v.as_bool().unwrap_or(false), Ordering::Relaxed);
                logged_dialog = false;
            }
            Err(e) => {
                dialog.store(false, Ordering::Relaxed);
                if !logged_dialog {
                    logged_dialog = true;
                    eprintln!("airplay: подсветка: dialog.active: {e}");
                }
            }
        }
        if Instant::now() >= next_spectrum {
            next_spectrum = Instant::now() + Duration::from_secs(1);
            match rt.block_on(host.call("music.spectrum", Value::Null, Duration::from_millis(400))) {
                Ok(v) => {
                    let playing = v.get("playing").and_then(Value::as_bool).unwrap_or(false);
                    let source = v["track"]["source"].as_str().unwrap_or("");
                    // Свою музыку Алиса рисует сама прошивкой — не мешаем.
                    external.store(playing && source != "alice", Ordering::Relaxed);
                    logged_spectrum = false;
                }
                Err(e) => {
                    external.store(false, Ordering::Relaxed);
                    if !logged_spectrum {
                        logged_spectrum = true;
                        eprintln!("airplay: подсветка: music.spectrum: {e}");
                    }
                }
            }
        }
        for _ in 0..2 {
            if stop.load(Ordering::Relaxed) {
                return;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pcm_sine(hz: f64, amp: f64, seconds: f64) -> Vec<u8> {
        let frames = (RATE * seconds).round() as usize;
        let mut out = Vec::with_capacity(frames * 4);
        for i in 0..frames {
            let t = i as f64 / RATE;
            let v = (amp * (2.0 * PI * hz * t).sin() * 32767.0).round() as i16;
            out.extend_from_slice(&v.to_le_bytes());
            out.extend_from_slice(&v.to_le_bytes());
        }
        out
    }

    #[test]
    fn six_bgr_pixels_and_latch_are_separate_messages() {
        let mut packets = vec![];
        let pixels = std::array::from_fn(|i| [1u8, 2, i as u8]);
        write_frame(&pixels, |bytes| {
            packets.push(bytes.to_vec());
            Ok(())
        })
        .unwrap();
        assert_eq!(packets, [vec![1, 0, 2, 1, 1, 2, 1, 2, 2, 1, 3, 2, 1, 4, 2, 1, 5, 2, 1], vec![0x25, 0xaa]]);
    }

    #[test]
    fn meter_hears_bass_and_kick() {
        let mut m = Meter::default();
        for _ in 0..8 {
            m.feed(&pcm_sine(63.0, 0.05, 0.02));
        }
        let quiet = m.snapshot();
        for _ in 0..2 {
            m.feed(&pcm_sine(63.0, 0.6, 0.02));
        }
        let loud = m.snapshot();
        assert!(loud.bands[0] > quiet.bands[0] + 0.2, "бас вырос: {:?} → {:?}", quiet.bands, loud.bands);
        assert!(loud.kick > 0.5, "удар замечен: {}", loud.kick);
        assert!(loud.loud > quiet.loud, "громкость выросла");
    }

    #[test]
    fn silence_decays() {
        let mut m = Meter::default();
        for _ in 0..10 {
            m.feed(&pcm_sine(63.0, 0.5, 0.02));
        }
        let before = m.snapshot();
        for _ in 0..40 {
            m.feed(&vec![0u8; 960 * 4]);
        }
        let after = m.snapshot();
        assert!(before.loud > 0.2 && after.loud < 0.05, "тишина гасит: {} → {}", before.loud, after.loud);
        assert!(after.bands[0] < before.bands[0] * 0.5);
    }

    #[test]
    fn rainbow_is_colorful_and_blinks_on_kick() {
        let mut a = Anim::default();
        let cfg = LedConfig::default();
        let calm = Feel { bands: [0.7; 6], loud: 0.8, kick: 0.0 };
        for _ in 0..30 {
            a.render(cfg, &calm, 1.0 / 30.0);
        }
        let no_kick = a.render(cfg, &calm, 1.0 / 30.0);
        let hit = Feel { kick: 1.0, ..calm };
        let with_kick = a.render(cfg, &hit, 1.0 / 30.0);
        let sum = |px: Pixels| px.iter().flatten().map(|&v| u64::from(v)).sum::<u64>();
        assert!(sum(with_kick) > sum(no_kick), "удар ярче: {} vs {}", sum(with_kick), sum(no_kick));
        let hues: std::collections::BTreeSet<i32> = with_kick
            .iter()
            .map(|p| {
                let max = *p.iter().max().unwrap() as i32;
                let min = *p.iter().min().unwrap() as i32;
                max - min
            })
            .collect();
        assert!(hues.iter().any(|&d| d > 60), "цвета разные: {with_kick:?}");
    }

    #[test]
    fn spectrum_lights_only_its_band() {
        let mut a = Anim::default();
        let cfg = LedConfig { mode: LedMode::Spectrum, brightness: 1.0 };
        let feel = Feel { bands: [0.9, 0.0, 0.0, 0.0, 0.0, 0.0], loud: 0.8, kick: 0.0 };
        let mut px = [[0u8; 3]; PIXELS];
        for _ in 0..40 {
            px = a.render(cfg, &feel, 1.0 / 30.0);
        }
        assert!(px[0].iter().any(|&v| v > 100), "бас горит: {px:?}");
        assert!(px[5].iter().all(|&v| v < 10), "верха молчат: {px:?}");
    }

    #[test]
    fn paused_glows_dim_violet() {
        let mut a = Anim::default();
        let cfg = LedConfig::default();
        let mut px = [[0u8; 3]; PIXELS];
        for _ in 0..60 {
            px = a.paused(cfg, 1.0 / 30.0);
        }
        assert!(px.iter().any(|p| p[2] > 30), "синий горит: {px:?}");
        assert!(px.iter().all(|p| p[0] < 200 && p[2] < 200), "не в полную яркость: {px:?}");
    }

    #[test]
    fn settings_parse_modes_and_brightness() {
        let mut s = Map::new();
        s.insert("led".into(), Value::String("Спектр".into()));
        s.insert("led_brightness".into(), json!(35));
        let cfg = LedConfig::from_settings(&s);
        assert_eq!(cfg.mode, LedMode::Spectrum);
        assert!((cfg.brightness - 0.35).abs() < 1e-9);
        assert_eq!(LedConfig::from_settings(&Map::new()), LedConfig::default());
    }
}
