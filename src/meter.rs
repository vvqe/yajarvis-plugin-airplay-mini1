//! Пульс AirPlay для отдельного плагина подсветки `mini1-ring`:
//! плагин AirPlay разбирает собственный PCM-поток (48 кГц stereo S16_LE)
//! на шесть полос, громкость и удары и отдаёт готовый снимок через инструмент `meter`.

use jarvis_plugin_sdk::{Value, json};
use std::{
    f64::consts::PI,
    sync::{Arc, Mutex},
    time::Instant,
};

pub const BANDS: usize = 6;
const RATE: f64 = 48_000.0;
/// Полосы от баса к верхам, Гц. Шесть светодиодов — шесть полос.
const CENTERS: [f64; BANDS] = [63.0, 160.0, 400.0, 1000.0, 2500.0, 6000.0];
/// Компенсация спада энергии к верхам, дБ.
const TILT: [f64; BANDS] = [0.0, 1.0, 3.0, 5.0, 8.0, 11.0];

fn approach(current: f64, target: f64, dt: f64, tau: f64) -> f64 {
    current + (target - current) * (1.0 - (-dt / tau.max(1e-3)).exp())
}

fn clamp01(v: f64) -> f64 {
    v.clamp(0.0, 1.0)
}

/// Текущий «слух» подсветки, снятый с потока PCM.
#[derive(Clone, Copy, Debug, Default)]
pub struct Feel {
    pub bands: [f64; BANDS],
    pub loud: f64,
    pub kick: f64,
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

/// Общий снимок пульса для чтения из RPC-потока и записи из аудиопотока.
pub struct MeterHandle {
    meter: Arc<Mutex<Meter>>,
}

impl MeterHandle {
    pub fn start() -> Arc<Self> {
        Arc::new(Self { meter: Arc::new(Mutex::new(Meter::default())) })
    }

    /// Анализ порции PCM из потока вывода (вызывается из аудиопотока, не блокируется).
    pub fn feed(&self, pcm: &[u8]) {
        if pcm.len() < 4 {
            return;
        }
        if let Ok(mut meter) = self.meter.try_lock() {
            meter.feed(pcm);
        }
    }

    /// Снимок для инструмента `meter`: `{bands:[6], loud, kick}`.
    pub fn sample(&self) -> Value {
        let feel = self.meter.lock().unwrap().snapshot();
        json!({ "bands": feel.bands, "loud": feel.loud, "kick": feel.kick })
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
    fn handle_exposes_meter_shape() {
        let h = MeterHandle::start();
        h.feed(&pcm_sine(63.0, 0.5, 0.1));
        let sample = h.sample();
        assert_eq!(sample["bands"].as_array().unwrap().len(), BANDS);
        assert!(sample["loud"].as_f64().unwrap() > 0.0);
        assert!(sample["kick"].is_number());
    }
}
