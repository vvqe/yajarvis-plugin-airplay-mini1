//! Очередь пакетов, декодеры и вывод звука точно в срок.
use crate::clock::{Clocks, now};
use std::{
    collections::VecDeque,
    io::Write,
    process::{Child, ChildStdin, Command, Stdio},
    sync::{Arc, Condvar, Mutex, OnceLock},
    time::Duration,
};
use symphonia_core::{
    audio::SampleBuffer,
    codecs::{CODEC_TYPE_AAC, CODEC_TYPE_ALAC, CodecParameters, Decoder as _, DecoderOptions},
    formats::Packet as SymPacket,
};

pub const OUT_RATE: f64 = 48_000.0;
/// Порция вывода, 20 мс.
const CHUNK: usize = 960;
const PIPE_BYTES: i32 = 8192;
const ALSA_US: u32 = 100_000;
/// Сколько звука впереди, когда запись упирается в заполненный буфер:
/// ALSA + порция в руках у aplay + две порции в канале. Проверено в tests/e2e.sh.
const OUT_DELAY: i64 = ALSA_US as i64 * 1000 + 3 * 20_000_000;
/// Мини 1: `mini1-pcm` копит 120 мс в ALSA и до 8192 байт (85 мс) моно в канале.
const MINI1_DELAY: i64 = 205_000_000;
/// Четыре секунды нулей.
const SILENCE: usize = 200;
const MAX_PACKETS: usize = 1024;
const MAX_BUFFERED: usize = 512;

pub type Frame = [i16; 2];

#[derive(Clone, Debug, PartialEq)]
pub enum Format {
    Alac { cookie: [u8; 24], rate: u32 },
    Aac { rate: u32 },
    /// PCM16 big-endian стерео.
    Pcm { rate: u32 },
}

impl Format {
    pub fn rate(&self) -> u32 {
        match self {
            Self::Alac { rate, .. } | Self::Aac { rate } | Self::Pcm { rate } => *rate,
        }
    }
    pub fn alac(fields: [u32; 11]) -> Self {
        let [frame, compat, depth, pb, mb, kb, ch, run, max, avg, rate] = fields;
        let mut c = [0; 24];
        c[..4].copy_from_slice(&frame.to_be_bytes());
        c[4..10].copy_from_slice(&[compat as u8, depth as u8, pb as u8, mb as u8, kb as u8, ch as u8]);
        c[10..12].copy_from_slice(&(run as u16).to_be_bytes());
        c[12..16].copy_from_slice(&max.to_be_bytes());
        c[16..20].copy_from_slice(&avg.to_be_bytes());
        c[20..].copy_from_slice(&rate.to_be_bytes());
        Self::Alac { cookie: c, rate }
    }
    /// Обычный ALAC из AirPlay: 352 отсчёта, 16 бит, стерео, 44,1 кГц.
    pub fn alac_default() -> Self {
        Self::alac([352, 0, 16, 40, 10, 14, 2, 255, 0, 0, 44100])
    }
}

enum Decoder {
    Aac(symphonia_codec_aac::AacDecoder),
    Alac(symphonia_codec_alac::AlacDecoder),
    Pcm,
}

impl Decoder {
    fn new(f: &Format) -> Result<Self, String> {
        let mut p = CodecParameters::new();
        p.with_sample_rate(f.rate());
        let e = |e: symphonia_core::errors::Error| e.to_string();
        Ok(match f {
            Format::Pcm { .. } => Self::Pcm,
            Format::Aac { rate } => {
                let asc: [u8; 2] = if *rate == 48000 { [0x11, 0x90] } else { [0x12, 0x10] };
                p.for_codec(CODEC_TYPE_AAC).with_extra_data(asc.into());
                Self::Aac(symphonia_codec_aac::AacDecoder::try_new(&p, &DecoderOptions::default()).map_err(e)?)
            }
            Format::Alac { cookie, .. } => {
                p.for_codec(CODEC_TYPE_ALAC).with_extra_data(cookie.to_vec().into());
                Self::Alac(symphonia_codec_alac::AlacDecoder::try_new(&p, &DecoderOptions::default()).map_err(e)?)
            }
        })
    }
    fn decode(&mut self, data: &[u8], out: &mut VecDeque<Frame>) -> Result<usize, String> {
        if data.is_empty() {
            return Ok(0);
        }
        let packet = SymPacket::new_from_slice(0, 0, 0, data);
        let decoded = match self {
            Self::Pcm => {
                out.extend(data.chunks_exact(4).map(|c| [i16::from_be_bytes([c[0], c[1]]), i16::from_be_bytes([c[2], c[3]])]));
                return Ok(data.len() / 4);
            }
            Self::Aac(d) => d.decode(&packet),
            Self::Alac(d) => d.decode(&packet),
        }
        .map_err(|e| e.to_string())?;
        let spec = *decoded.spec();
        let mut buf = SampleBuffer::<i16>::new(decoded.capacity() as u64, spec);
        buf.copy_interleaved_ref(decoded);
        let n = spec.channels.count().max(1);
        let s = buf.samples();
        out.extend(s.chunks_exact(n).map(|c| [c[0], c[n.min(2) - 1]]));
        Ok(s.len() / n)
    }
}

/// Ресемплер на окне sinc: 16 отводов, шаг меняется на ходу под часы отправителя.
struct Resampler {
    table: Vec<[f32; TAPS]>,
    frac: f64,
}
const TAPS: usize = 16;
const PHASES: usize = 256;

impl Resampler {
    fn new() -> Self {
        let table = (0..=PHASES)
            .map(|p| {
                let mut row: [f32; TAPS] = std::array::from_fn(|i| {
                    let x = i as f64 - (TAPS / 2 - 1) as f64 - p as f64 / PHASES as f64;
                    let w = 0.5 + 0.5 * (std::f64::consts::PI * x / (TAPS / 2) as f64).cos();
                    let a = std::f64::consts::PI * x;
                    let s = if x.abs() < 1e-9 { 1.0 } else { a.sin() / a };
                    if x.abs() >= (TAPS / 2) as f64 { 0.0 } else { (s * w) as f32 }
                });
                let sum: f32 = row.iter().sum();
                row.iter_mut().for_each(|v| *v /= sum);
                row
            })
            .collect();
        Self { table, frac: 0.0 }
    }
    /// Сколько исходных отсчётов нужно, чтобы получить `n` готовых.
    fn need(&self, n: usize, step: f64) -> usize {
        (self.frac + step * n as f64) as usize + TAPS + 1
    }
    fn run(&mut self, src: &mut VecDeque<Frame>, n: usize, step: f64, out: &mut Vec<Frame>) -> usize {
        let s = src.make_contiguous();
        let mut pos = 0usize;
        for _ in 0..n {
            let ph = self.frac * PHASES as f64;
            let (i, t) = (ph as usize, ph.fract() as f32);
            let (a, b) = (&self.table[i], &self.table[i + 1]);
            let (mut l, mut r) = (0f32, 0f32);
            for (k, f) in s[pos..pos + TAPS].iter().enumerate() {
                let c = a[k] + (b[k] - a[k]) * t;
                l += c * f[0] as f32;
                r += c * f[1] as f32;
            }
            out.push([l.round() as i16, r.round() as i16]);
            self.frac += step;
            let whole = self.frac as usize;
            pos += whole;
            self.frac -= whole as f64;
        }
        src.drain(..pos);
        pos
    }
}

struct Packet {
    seq: u32,
    ts: u32,
    data: Vec<u8>,
}

#[derive(Default)]
struct State {
    owner: u64,
    format: Option<Format>,
    queue: VecDeque<Packet>,
    /// (отсчёт RTP, время отправителя, чьи часы)
    anchor: Option<(u32, i64, u64)>,
    playing: bool,
    generation: u64,
    floor: Option<u32>,
    drop_until: Option<(u32, u32)>,
    volume_db: f32,
    duck: f32,
    shift_ns: i64,
    /// До этого времени пакеты синхронизации не включают звук: его только что остановили с колонки.
    hold: i64,
    /// Пауза с колонки, о которой отправитель не знает: он команд не принимает и играет дальше.
    local: bool,
    /// Поток идёт, но в нём давно одни нули.
    silent: bool,
    quit: bool,
}

impl State {
    fn level(&self) -> f32 {
        if self.volume_db <= -100.0 { 0.0 } else { 10f32.powf(self.volume_db.min(0.0) / 20.0) * self.duck }
    }
}

/// Ответ ядра на порцию звука: что вывести на динамик, держит ли ядро темп, выход Bluetooth.
pub struct Routed {
    pub pcm: Vec<u8>,
    pub paced: bool,
    pub device: Option<String>,
}
pub type Router = Box<dyn Fn(bool, &[u8]) -> Option<Routed> + Send>;

pub struct Player {
    st: Mutex<State>,
    cv: Condvar,
    pub clocks: Arc<Clocks>,
    /// Звук в потоке пропал или появился.
    pub changed: OnceLock<Box<dyn Fn() + Send + Sync>>,
    /// Готовый stereo PCM16 48 кГц (после эквалайзера и мультирума) — для подсветки.
    pub on_pcm: OnceLock<Box<dyn Fn(&[u8]) + Send + Sync>>,
}

fn after(a: u32, b: u32) -> i32 {
    a.wrapping_sub(b) as i32
}

impl Player {
    pub fn new(clocks: Arc<Clocks>) -> Arc<Self> {
        Arc::new(Self { st: Mutex::new(State { duck: 1.0, volume_db: -15.0, hold: i64::MIN, ..Default::default() }), cv: Condvar::new(), clocks, changed: OnceLock::new(), on_pcm: OnceLock::new() })
    }
    fn with<T>(&self, owner: u64, f: impl FnOnce(&mut State) -> T) -> Option<T> {
        let mut st = self.st.lock().unwrap();
        let out = (owner != 0 && st.owner == owner).then(|| f(&mut st));
        self.cv.notify_all();
        out
    }
    /// Новый поток забирает вывод себе.
    pub fn open(&self, owner: u64, format: Format) {
        let mut st = self.st.lock().unwrap();
        *st = State {
            owner,
            format: Some(format),
            generation: st.generation + 1,
            volume_db: st.volume_db,
            duck: st.duck,
            shift_ns: st.shift_ns,
            hold: i64::MIN,
            ..Default::default()
        };
        self.cv.notify_all();
    }
    pub fn close(&self, owner: u64) {
        self.with(owner, |s| {
            s.owner = 0;
            s.format = None;
            s.queue.clear();
            s.playing = false;
            s.generation += 1;
        });
    }
    pub fn quit(&self) {
        self.st.lock().unwrap().quit = true;
        self.cv.notify_all();
    }
    pub fn set_volume(&self, db: f32) {
        self.st.lock().unwrap().volume_db = db;
    }
    pub fn set_duck(&self, v: f32) {
        self.st.lock().unwrap().duck = v.clamp(0.0, 1.0);
    }
    pub fn set_shift(&self, ms: i64) {
        self.st.lock().unwrap().shift_ns = ms * 1_000_000;
    }
    pub fn playing(&self) -> bool {
        self.st.lock().unwrap().playing
    }
    /// Есть открытый поток (играет или стоит на паузе).
    pub fn connected(&self) -> bool {
        self.st.lock().unwrap().owner != 0
    }
    /// Действительно слышно: поток идёт, и в нём не тишина.
    pub fn sounding(&self) -> bool {
        let st = self.st.lock().unwrap();
        st.playing && !st.silent
    }

    /// Кладёт пакет по порядку времени. Возвращает false, если пакет не нужен.
    pub fn push(&self, owner: u64, seq: u32, ts: u32, data: Vec<u8>) -> bool {
        self.with(owner, |s| {
            if s.floor.is_some_and(|f| after(ts, f) < 0) {
                return false;
            }
            if let Some((from, until)) = s.drop_until {
                if seq.wrapping_sub(from) & 0xff_ffff <= until.wrapping_sub(from) & 0xff_ffff {
                    return false;
                }
                s.drop_until = None;
            }
            let at = s.queue.iter().rposition(|p| after(ts, p.ts) >= 0).map_or(0, |i| i + 1);
            if at > 0 && s.queue[at - 1].ts == ts {
                return false;
            }
            s.queue.insert(at, Packet { seq, ts, data });
            if s.queue.len() > MAX_PACKETS {
                s.queue.pop_front();
            }
            true
        })
        .unwrap_or(false)
    }
    /// То же для потока TCP: ждёт места, чтобы отправитель притормозил.
    pub fn push_wait(&self, owner: u64, seq: u32, ts: u32, data: Vec<u8>) -> bool {
        let mut st = self.st.lock().unwrap();
        while st.owner == owner && !st.quit && st.queue.len() >= MAX_BUFFERED {
            st = self.cv.wait_timeout(st, Duration::from_millis(500)).unwrap().0;
        }
        if st.owner != owner || st.quit {
            return false;
        }
        drop(st);
        self.push(owner, seq, ts, data);
        true
    }
    /// Привязка отсчёта к часам отправителя; запускает воспроизведение.
    pub fn anchor(&self, owner: u64, rtp: u32, remote: i64, clock: u64) {
        self.with(owner, |s| {
            s.anchor = Some((rtp, remote, clock));
            s.playing = true;
            s.local = false;
        });
    }
    /// То же из пакета синхронизации обычного потока. Отправитель (например PipeWire) может
    /// перескочить на другие метки времени: всё, что от них далеко, уже не прозвучит.
    pub fn sync(&self, owner: u64, rtp: u32, remote: i64, clock: u64) {
        let held = self.with(owner, |s| {
            let far = s.format.as_ref().map_or(44100, Format::rate) as i32 * 10;
            let near = |ts: u32| (-far..far).contains(&after(ts, rtp));
            if s.floor.is_some_and(|f| !near(f)) {
                s.floor = None;
            }
            s.queue.retain(|p| near(p.ts));
            now() < s.hold || s.local
        });
        if held == Some(false) {
            self.anchor(owner, rtp, remote, clock);
        }
    }
    /// Остановка с колонки: молчим сразу, не дожидаясь отправителя.
    pub fn hold(&self, owner: u64) {
        self.with(owner, |s| s.hold = now() + 4_000_000_000);
        self.pause(owner);
    }
    /// Пауза для отправителя без пульта: поток принимаем, но не играем.
    pub fn local_pause(&self, owner: u64) {
        self.with(owner, |s| s.local = true);
        self.pause(owner);
    }
    /// Снимает такую паузу. Возвращает false, если её не было.
    pub fn local_resume(&self, owner: u64) -> bool {
        self.with(owner, |s| {
            let was = std::mem::take(&mut s.local);
            if was {
                s.hold = i64::MIN;
                s.playing = s.anchor.is_some();
                s.generation += 1;
            }
            was
        }) == Some(true)
    }
    pub fn pause(&self, owner: u64) {
        self.with(owner, |s| {
            s.playing = false;
            s.generation += 1;
        });
    }
    /// Сброс до отметки времени (AirPlay 1 и обычный поток AirPlay 2).
    pub fn flush_to(&self, owner: u64, ts: Option<u32>) {
        self.with(owner, |s| {
            let floor = ts.or_else(|| s.queue.back().map(|p| p.ts.wrapping_add(1)));
            match floor {
                Some(f) => s.queue.retain(|p| after(p.ts, f) >= 0),
                None => s.queue.clear(),
            }
            s.floor = floor;
            s.hold = i64::MIN;
            s.local = false;
            s.anchor = None;
            s.playing = false;
            s.generation += 1;
        });
    }
    /// Сброс по номерам пакетов (буферизованный поток AirPlay 2).
    pub fn flush_seq(&self, owner: u64, from: Option<u32>, until: u32) {
        self.with(owner, |s| {
            let start = from.or_else(|| s.queue.front().map(|p| p.seq)).unwrap_or(until.wrapping_sub(0x7f_ffff) & 0xff_ffff);
            let inside = |q: u32| q.wrapping_sub(start) & 0xff_ffff <= until.wrapping_sub(start) & 0xff_ffff;
            s.queue.retain(|p| !inside(p.seq));
            s.drop_until = Some((start, until));
            s.generation += 1;
        });
    }

    /// Поток вывода. Живёт всё время работы приёмника.
    pub fn run(self: Arc<Self>, router: Option<Router>, sink: Sink) {
        let out_delay = if sink.mini1.is_some() { MINI1_DELAY } else { OUT_DELAY };
        let prefill = (out_delay / 20_000_000) as usize + 2;
        let mut out = Output { sink, child: None, device: "default".into(), mono: false };
        let mut rs = Resampler::new();
        let mut decoder: Option<Decoder> = None;
        let mut src: VecDeque<Frame> = VecDeque::new();
        let mut src_ts = 0u32;
        let (mut generation, mut owner) = (u64::MAX, 0);
        let (mut started, mut error) = (false, 0f64);
        let (mut idle, mut chunks, mut gain) = (0usize, 0usize, 0f32);
        let mut zeros = 0usize;
        let mut routed = false;
        let mut paced = false;
        let mut chunk: Vec<Frame> = Vec::with_capacity(CHUNK);
        loop {
            chunk.clear();
            let mut st = self.st.lock().unwrap();
            if st.quit {
                return;
            }
            if st.generation != generation {
                if st.owner != owner {
                    decoder = None;
                    owner = st.owner;
                }
                generation = st.generation;
                src.clear();
                (started, error) = (false, 0.0);
                rs.frac = 0.0;
                if matches!(st.format, Some(Format::Aac { .. })) {
                    decoder = None;
                }
            }
            let ready = st.playing && st.anchor.is_some();
            if !ready && out.child.is_none() {
                drop(self.cv.wait_timeout(st, Duration::from_millis(500)).unwrap());
                continue;
            }
            let target = |ts: u32, st: &State| -> Option<i64> {
                let (rtp, remote, clock) = st.anchor?;
                let rate = st.format.as_ref()?.rate() as i64;
                Some(self.clocks.local(clock, remote)? + after(ts, rtp) as i64 * 1_000_000_000 / rate + st.shift_ns)
            };
            let rate = st.format.as_ref().map_or(44100, Format::rate) as f64;
            if out.child.is_none() && !paced {
                // Карту занимаем, только когда звук вот-вот нужен.
                let soon = st.queue.front().and_then(|p| target(p.ts, &st)).is_some_and(|t| t < now() + out_delay + 1_000_000_000);
                if !soon {
                    drop(self.cv.wait_timeout(st, Duration::from_millis(100)).unwrap());
                    continue;
                }
            }
            // Когда прозвучит то, что запишем сейчас.
            let audible = now() + out_delay;
            if ready {
                if !started {
                    // Просроченное не догоняем, а пропускаем.
                    while let Some(p) = st.queue.front() {
                        match target(p.ts, &st) {
                            Some(t) if t < audible - 5_000_000 && src.is_empty() => {
                                st.queue.pop_front();
                                self.cv.notify_all();
                            }
                            _ => break,
                        }
                    }
                }
                let step = rate / OUT_RATE;
                let need = rs.need(CHUNK, step * 1.003);
                while src.len() < need {
                    let Some(p) = st.queue.front() else { break };
                    if src.is_empty() {
                        src_ts = p.ts;
                    }
                    let tail = src_ts.wrapping_add(src.len() as u32);
                    let gap = after(p.ts, tail);
                    if gap > 0 {
                        // Потерянный пакет: сохраняем ход времени тишиной.
                        if gap as f64 > rate / 2.0 {
                            if src.len() < TAPS + 1 {
                                src.clear();
                                started = false;
                                continue;
                            }
                            break;
                        }
                        src.extend(std::iter::repeat_n([0, 0], gap as usize));
                        continue;
                    }
                    let p = st.queue.pop_front().unwrap();
                    self.cv.notify_all();
                    if gap < 0 {
                        continue;
                    }
                    let format = st.format.clone().unwrap();
                    // Декодируем без блокировки: приём пакетов не ждёт.
                    drop(st);
                    if decoder.is_none() {
                        match Decoder::new(&format) {
                            Ok(d) => decoder = Some(d),
                            Err(e) => eprintln!("airplay: декодер: {e}"),
                        }
                    }
                    if let Some(d) = &mut decoder
                        && let Err(e) = d.decode(&p.data, &mut src)
                    {
                        eprintln!("airplay: пакет {}: {e}", p.seq);
                    }
                    st = self.st.lock().unwrap();
                    if st.generation != generation {
                        break;
                    }
                }
                if st.generation != generation {
                    continue;
                }
                if src.len() >= need
                    && chunks >= prefill
                    && let Some(t) = target(src_ts, &st)
                {
                    let late = (now() + out_delay - t) as f64 / 1e9; // плюс — опаздываем
                    if !started {
                        if late > 0.0 {
                            let cut = ((late * rate) as usize).min(src.len());
                            src.drain(..cut);
                            src_ts = src_ts.wrapping_add(cut as u32);
                            if cut as f64 + 1.0 >= late * rate && src.len() >= need {
                                started = true;
                            } else {
                                continue;
                            }
                        } else if -late * OUT_RATE < CHUNK as f64 {
                            chunk.resize((-late * OUT_RATE) as usize, [0, 0]);
                            started = true;
                        }
                        if started {
                            error = 0.0;
                            // Плавно входим только в середину звука, начало дорожки не трогаем.
                            gain = if late > 0.0 { 0.0 } else { st.level() };
                        }
                    } else if !paced {
                        error += (late - error) * 0.02;
                        if error.abs() > 0.08 {
                            eprintln!("airplay: расхождение {:.0} мс, выравниваю", error * 1000.0);
                            started = false;
                            continue;
                        }
                    }
                    if started {
                        // Подстройка скорости до 0,3 %: на слух незаметно.
                        let adjust = if paced { 0.0 } else { (error / 4.0).clamp(-0.003, 0.003) };
                        let left = CHUNK - chunk.len();
                        let used = rs.run(&mut src, left, step * (1.0 + adjust), &mut chunk);
                        src_ts = src_ts.wrapping_add(used as u32);
                    }
                } else if src.len() < need && started && st.queue.is_empty() {
                    started = false;
                    src.clear();
                }
            }
            // Компьютер шлёт поток и без музыки. Долгие нули — не музыка, а пауза.
            let loud = chunk.iter().flatten().any(|v| v.unsigned_abs() > 2);
            zeros = if loud || !ready { 0 } else { zeros + 1 };
            let silent = zeros > SILENCE;
            let flipped = std::mem::replace(&mut st.silent, silent) != silent;
            let level = st.level();
            let live = started;
            drop(st);
            if flipped && let Some(f) = self.changed.get() {
                f();
            }
            chunk.resize(CHUNK, [0, 0]);
            idle = if live { 0 } else { idle + 1 };
            if idle > 100 {
                // Две секунды тишины: отпускаем звуковую карту.
                out.close();
                if routed && let Some(r) = &router {
                    r(false, &[]);
                }
                (routed, paced, chunks, idle) = (false, false, 0, 0);
                continue;
            }
            let mut pcm = Vec::with_capacity(CHUNK * 4);
            for f in &chunk {
                gain += (level - gain) * 0.002;
                for v in f {
                    pcm.extend_from_slice(&((*v as f32 * gain) as i16).to_le_bytes());
                }
            }
            // Эквалайзер, мультирум и Bluetooth ядра. Пока они выключены, спрашиваем раз в секунду.
            if let Some(r) = &router
                && (routed || chunks.is_multiple_of(50))
            {
                match r(chunks == 0, &pcm) {
                    Some(a) => {
                        (routed, paced) = (true, a.paced);
                        out.select(a.device.as_deref());
                        pcm = a.pcm;
                    }
                    None => {
                        (routed, paced) = (false, false);
                        out.select(None);
                    }
                }
            }
            if out.child.is_none() && chunks > 0 && !paced {
                chunks = 0;
            }
            if let Err(e) = out.write(&pcm) {
                eprintln!("airplay: вывод: {e}");
                out.close();
                (chunks, started) = (0, false);
                std::thread::sleep(Duration::from_millis(500));
                continue;
            }
            if let Some(f) = self.on_pcm.get() {
                f(&pcm);
            }
            chunks += 1;
        }
    }
}

/// Куда писать: обычно aplay, на Мини 1 — `mini1-pcm`; в проверках — своя программа или файл.
#[derive(Clone)]
pub struct Sink {
    pub aplay: String,
    pub mini1: Option<String>,
}

struct Output {
    sink: Sink,
    child: Option<(Child, ChildStdin)>,
    device: String,
    /// Пишем в `mini1-pcm`: он ждёт моно S16_LE 48 кГц.
    mono: bool,
}

/// Стерео S16_LE → моно S16_LE, как в ядре YaJarvis (`downmix` в mp3_stream.rs).
fn downmix(stereo: &[u8], out: &mut Vec<u8>) {
    out.clear();
    out.reserve(stereo.len() / 2);
    for frame in stereo.chunks_exact(4) {
        let left = i16::from_le_bytes([frame[0], frame[1]]) as i32;
        let right = i16::from_le_bytes([frame[2], frame[3]]) as i32;
        out.extend_from_slice(&(((left + right) / 2) as i16).to_le_bytes());
    }
}

impl Output {
    fn select(&mut self, device: Option<&str>) {
        let device = device.unwrap_or("default");
        if device != self.device {
            self.close();
            self.device = device.into();
        }
    }
    fn close(&mut self) {
        self.mono = false;
        if let Some((mut child, stdin)) = self.child.take() {
            drop(stdin);
            for _ in 0..50 {
                if matches!(child.try_wait(), Ok(Some(_)) | Err(_)) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            let _ = child.kill();
            let _ = child.wait();
        }
    }
    fn write(&mut self, pcm: &[u8]) -> std::io::Result<()> {
        if pcm.is_empty() {
            return Ok(());
        }
        if self.child.is_none() {
            use std::os::fd::AsRawFd;
            // На Мини 1 нет пригодного aplay: ядро выводит звук через 32-битный
            // helper mini1-pcm, который читает моно 48 кГц и сам микширует с Алисой.
            let use_helper = self.device == "default" && self.sink.mini1.is_some();
            let mut cmd = if use_helper {
                let mut c = Command::new(self.sink.mini1.as_deref().unwrap());
                c.arg("48000").env("LD_LIBRARY_PATH", crate::station::HELPER_LD);
                c
            } else {
                let program = if std::path::Path::new(&self.sink.aplay).exists() { self.sink.aplay.as_str() } else { "aplay" };
                let mut c = Command::new(program);
                c.args(["-q", "-D", &self.device, "-t", "raw", "-f", "S16_LE", "-r", "48000", "-c", "2"])
                    .args(["-B", &ALSA_US.to_string(), "-F", &(ALSA_US / 5).to_string()])
                    .env("PATH", "/system/workdir/bin:/usr/sbin:/usr/bin:/sbin:/bin");
                c
            };
            let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::null()).spawn()?;
            let stdin = child.stdin.take().unwrap();
            // Маленький канал: меньше задержка паузы и точнее синхронизация.
            unsafe { libc::fcntl(stdin.as_raw_fd(), libc::F_SETPIPE_SZ, PIPE_BYTES) };
            self.mono = use_helper;
            self.child = Some((child, stdin));
        }
        if self.mono {
            let mut mono = Vec::new();
            downmix(pcm, &mut mono);
            self.child.as_mut().unwrap().1.write_all(&mono)
        } else {
            self.child.as_mut().unwrap().1.write_all(pcm)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Весь путь вывода: музыка, шесть секунд нулей, снова музыка.
    #[test]
    fn long_zeros_are_not_music() {
        let p = Player::new(Arc::new(Clocks::default()));
        let sink = Sink { aplay: concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fake-aplay").into(), mini1: None };
        let q = p.clone();
        let t = std::thread::spawn(move || q.run(None, sink));
        p.open(7, Format::Pcm { rate: 44100 });
        let start = now() + 500_000_000;
        p.clocks.add(crate::clock::NTP, 0, 0);
        p.sync(7, 0, start, crate::clock::NTP);
        let mut seen = vec![];
        for n in 0..11 * 100u32 {
            let loud = !(200..800).contains(&n);
            let v: i16 = if loud { 1000 } else { 0 };
            let ts = n * 441;
            p.push(7, n, ts, v.to_be_bytes().repeat(882));
            while now() < start + (n as i64 - 40) * 10_000_000 {
                std::thread::sleep(Duration::from_millis(5));
            }
            if n % 10 == 0 {
                seen.push((n / 10, p.sounding()));
            }
        }
        p.quit();
        t.join().unwrap();
        let off = seen.iter().find(|x| !x.1).expect("тишина не замечена").0;
        let on = seen.iter().rfind(|x| !x.1).unwrap().0;
        assert!((55..70).contains(&off) && (78..90).contains(&on), "тишина с {off} до {on}");
    }

    #[test]
    fn pause_without_remote() {
        let p = Player::new(Arc::new(Clocks::default()));
        p.open(7, Format::Pcm { rate: 44100 });
        p.sync(7, 0, 0, 1);
        assert!(p.sounding());
        p.local_pause(7);
        // Отправитель о паузе не знает и продолжает слать синхронизацию.
        p.sync(7, 44100, 1_000_000_000, 1);
        assert!(!p.playing());
        assert!(p.local_resume(7) && p.playing() && !p.local_resume(7));
        // Отправитель сам остановился и начал снова: пауза больше не действует.
        p.local_pause(7);
        p.flush_to(7, None);
        p.sync(7, 0, 0, 1);
        assert!(p.playing());
    }

    #[test]
    fn resampler_keeps_tone_and_length() {
        let mut src: VecDeque<Frame> = (0..44100)
            .map(|i| {
                let v = ((i as f64 * 1000.0 * std::f64::consts::TAU / 44100.0).sin() * 20000.0) as i16;
                [v, -v]
            })
            .collect();
        let mut rs = Resampler::new();
        let mut out = Vec::new();
        while src.len() >= rs.need(CHUNK, 0.91875) {
            rs.run(&mut src, CHUNK, 0.91875, &mut out);
        }
        assert!((out.len() as i64 - 48000).abs() < 1000);
        // Сдвиг ядра фильтра — 7 исходных отсчётов.
        for (i, f) in out.iter().enumerate().skip(100) {
            let t = (i as f64 * 0.91875 + 7.0) / 44100.0;
            let want = (t * 1000.0 * std::f64::consts::TAU).sin() * 20000.0;
            assert!((f[0] as f64 - want).abs() < 60.0, "{i}: {} и {want}", f[0]);
            assert_eq!(f[0], -f[1]);
        }
    }

    #[test]
    fn downmix_averages_stereo_frames() {
        let stereo: Vec<u8> = [1000i16, -1000, 2000, 400, -300, -300]
            .into_iter()
            .flat_map(i16::to_le_bytes)
            .collect();
        let mut mono = Vec::new();
        downmix(&stereo, &mut mono);
        let got: Vec<i16> = mono.chunks_exact(2).map(|c| i16::from_le_bytes([c[0], c[1]])).collect();
        assert_eq!(got, [0, 1200, -300]);
    }

    #[cfg(unix)]
    #[test]
    fn mini1_helper_gets_48000_and_mono_pcm() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("airplay-mini1-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let helper = dir.join("mini1-pcm");
        let out_file = dir.join("out.raw");
        let arg_file = dir.join("arg.txt");
        let ld_file = dir.join("ld.txt");
        std::fs::write(
            &helper,
            format!(
                "#!/bin/sh\nprintf '%s' \"$1\" > '{}'\nprintf '%s' \"$LD_LIBRARY_PATH\" > '{}'\ncat > '{}'\n",
                arg_file.display(),
                ld_file.display(),
                out_file.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut out = Output {
            sink: Sink { aplay: "/nonexistent/aplay".into(), mini1: Some(helper.to_string_lossy().into_owned()) },
            child: None,
            device: "default".into(),
            mono: false,
        };
        let stereo: Vec<u8> = [1000i16, -1000, 2000, 400, -300, -300]
            .into_iter()
            .flat_map(i16::to_le_bytes)
            .collect();
        out.write(&stereo).unwrap();
        out.write(&stereo).unwrap();
        out.close();
        assert_eq!(std::fs::read_to_string(&arg_file).unwrap(), "48000");
        assert_eq!(std::fs::read_to_string(&ld_file).unwrap(), crate::station::HELPER_LD);
        let got: Vec<i16> = std::fs::read(&out_file)
            .unwrap()
            .chunks_exact(2)
            .map(|c| i16::from_le_bytes([c[0], c[1]]))
            .collect();
        assert_eq!(got, [0, 1200, -300, 0, 1200, -300]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn queue_orders_and_flushes() {
        let p = Player::new(Arc::default());
        p.open(1, Format::alac_default());
        assert!(p.push(1, 2, 704, vec![2]));
        assert!(p.push(1, 1, 352, vec![1]));
        assert!(!p.push(1, 1, 352, vec![1]));
        assert!(!p.push(9, 3, 1056, vec![3]));
        assert_eq!(p.st.lock().unwrap().queue.iter().map(|p| p.seq).collect::<Vec<_>>(), [1, 2]);
        p.flush_to(1, Some(704));
        assert!(!p.push(1, 1, 352, vec![1]));
        assert_eq!(p.st.lock().unwrap().queue.len(), 1);
        // Отправитель перескочил назад: старая отметка сброса больше не мешает.
        p.sync(1, 0u32.wrapping_sub(9_000_000), 0, 0);
        assert!(p.push(1, 9, 0u32.wrapping_sub(8_999_000), vec![1]));
        assert_eq!(p.st.lock().unwrap().queue.len(), 1);
        assert!(p.playing());
        p.hold(1);
        p.sync(1, 0u32.wrapping_sub(9_000_000), 0, 0);
        assert!(!p.playing());
        p.flush_to(1, None);
        p.sync(1, 0u32.wrapping_sub(9_000_000), 0, 0);
        assert!(p.playing());
        p.open(2, Format::Aac { rate: 44100 });
        for i in 0..5 {
            p.push(2, i, i * 1024, vec![0]);
        }
        p.flush_seq(2, None, 2);
        assert_eq!(p.st.lock().unwrap().queue.front().unwrap().seq, 3);
        assert!(!p.push(2, 1, 1024, vec![0]));
        assert!(p.push(2, 7, 7168, vec![0]));
    }
}
