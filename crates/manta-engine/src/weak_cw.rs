//! Bounded keyed-CW evidence collected before a weak proposal owns a channel.

use manta_dsp::channelizer::{phase_position, HopOutput};
use manta_dsp::frontend::{PulseBank, SteeredFrontend, GROUP_DELAY_HOPS};
use num_complex::{Complex32, Complex64};

pub(crate) const SCAN_HOPS: u64 = 15;
pub(crate) const MAX_PROBES: usize = 16;
pub(crate) const EXPIRY_HOPS: u64 = 750;
const PHASE_HOPS: usize = 76;
const COHERENCE_LAG: usize = 8;
const MIN_CARRIER_COHERENCE: f64 = 0.24;
const PULSE_HOPS: [usize; 3] = PulseBank::LENGTHS;

#[derive(Clone, Copy)]
pub(crate) struct Sample {
    pub(crate) hop: u64,
    pub(crate) sample_ts: u64,
    pub(crate) raw_power: f32,
    pub(crate) snr_db: f32,
    bins: [Complex32; 3],
}

pub(crate) struct Probe {
    pub(crate) channel: usize,
    pub(crate) born: u64,
    pub(crate) samples: Vec<Sample>,
    noise: f32,
    phase: Complex64,
    phase_weight: f64,
    carrier_lag: Complex64,
    carrier_power: f64,
    pos: Option<f64>,
    filters: PulseBank,
    keying: [Keying; 3],
}

#[derive(Default)]
pub(crate) struct Keying {
    down: bool,
    run: usize,
    marks: u32,
    spaces: u32,
    error: usize,
}

impl Keying {
    pub(crate) fn push(&mut self, down: bool, dit: usize) {
        if down == self.down {
            self.run += 1;
            return;
        }
        let error = [dit, 3 * dit, if self.down { 3 * dit } else { 7 * dit }]
            .iter()
            .map(|&expected| expected.abs_diff(self.run))
            .min()
            .unwrap();
        if error <= dit.div_ceil(3) {
            self.error += error;
            if self.down {
                self.marks += 1;
            } else {
                self.spaces += 1;
            }
        } else {
            self.marks = 0;
            self.spaces = 0;
            self.error = 0;
        }
        self.down = down;
        self.run = 1;
    }

    pub(crate) fn observe(&mut self, power: f32, noise: f32, dit: usize) -> bool {
        let before = self.marks;
        let threshold = if self.down { 2.5 } else { 4.0 };
        self.push(power >= threshold * noise, dit);
        self.marks > before && self.qualifies()
    }

    pub(crate) fn qualifies(&self) -> bool {
        self.marks >= 3 && self.spaces >= 2
    }
}

impl Sample {
    fn new(channel: usize, hop: &HopOutput, sample_ts: u64, snr_db: f32) -> Self {
        let n = hop.x.len();
        let bins = [(channel + n - 1) % n, channel, (channel + 1) % n].map(|k| hop.x[k]);
        Self {
            hop: hop.m,
            sample_ts,
            raw_power: hop.power[channel],
            snr_db,
            bins,
        }
    }

    fn adjacent(&self, channel: usize, pos: f64, n: usize) -> (Complex32, usize) {
        if pos < channel as f64 {
            (self.bins[0], (channel + n - 1) % n)
        } else {
            (self.bins[2], (channel + 1) % n)
        }
    }

    pub(crate) fn filter(
        &self,
        frontend: &mut SteeredFrontend,
        channel: usize,
        pos: f64,
        n: usize,
    ) -> f32 {
        let (x_partner, partner) = self.adjacent(channel, pos, n);
        frontend.push(self.bins[1], x_partner, channel, partner, pos, self.hop)
    }
}

impl Probe {
    pub(crate) fn new(channel: usize, born: u64, noise: f32) -> Self {
        Self {
            channel,
            born,
            samples: Vec::with_capacity(EXPIRY_HOPS as usize),
            noise,
            phase: Complex64::default(),
            phase_weight: 0.0,
            carrier_lag: Complex64::default(),
            carrier_power: 0.0,
            pos: None,
            filters: PulseBank::default(),
            keying: std::array::from_fn(|_| Keying::default()),
        }
    }

    pub(crate) fn push(
        &mut self,
        hop: &HopOutput,
        sample_ts: u64,
        snr_db: f32,
        phase: Option<Complex64>,
    ) -> Option<(f64, usize)> {
        if let Some(phase) = phase {
            self.phase += phase;
            self.phase_weight += phase.norm();
        }
        let sample = Sample::new(self.channel, hop, sample_ts, snr_db);
        if let Some(earlier) = self.samples.len().checked_sub(COHERENCE_LAG) {
            let a = sample.bins[1];
            let b = self.samples[earlier].bins[1];
            let lag = a * b.conj();
            self.carrier_lag += Complex64::new(f64::from(lag.re), f64::from(lag.im));
            self.carrier_power += (f64::from(a.norm_sqr()) + f64::from(b.norm_sqr())) * 0.5;
        }
        self.samples.push(sample);
        let n = hop.x.len();
        let floor = self.noise;
        let channel = self.channel;
        let push = |sample: &Sample,
                    filters: &mut PulseBank,
                    keying: &mut [Keying; 3],
                    i: usize,
                    pos: f64| {
            let (x_partner, partner) = sample.adjacent(channel, pos, n);
            let amplitudes =
                filters.push(sample.bins[1], x_partner, channel, partner, pos, sample.hop);
            if i >= 2 * GROUP_DELAY_HOPS {
                for ((state, dit), amp) in keying.iter_mut().zip(PULSE_HOPS).zip(amplitudes) {
                    state.observe(amp * amp, pulse_noise(floor, dit), dit);
                }
            }
        };
        let pos = if let Some(pos) = self.pos {
            push(
                &sample,
                &mut self.filters,
                &mut self.keying,
                self.samples.len() - 1,
                pos,
            );
            pos
        } else {
            if self.samples.len() < PHASE_HOPS || self.phase.norm() < 0.85 * self.phase_weight {
                return None;
            }
            let pos = phase_position(self.phase, channel as f64)?;
            if (pos - channel as f64).abs() > 0.5 {
                return None;
            }
            self.pos = Some(pos);
            for (i, sample) in self.samples.iter().enumerate() {
                push(sample, &mut self.filters, &mut self.keying, i, pos);
            }
            pos
        };
        // Keep the estimate stable across the measured transmission. The
        // strongest-bin lag continues to verify the initial carrier.
        let latest_pos = phase_position(self.phase, pos)?;
        if (latest_pos - pos).abs() > 0.12 || self.phase.norm() < 0.8 * self.phase_weight {
            return None;
        }
        let (_, dit) = self
            .keying
            .iter()
            .zip(PULSE_HOPS)
            .filter(|(p, _)| p.qualifies())
            .min_by_key(|(p, _)| p.error)?;
        // Adjacent PFB hops share noise. Validate the carrier at two
        // channel intervals (eight hops), where this correlation is much
        // smaller. Even lag cancels the odd-channel sign correction.
        let phase = std::f64::consts::TAU * (pos - self.channel as f64) * COHERENCE_LAG as f64
            / manta_dsp::channelizer::CHANNELS_PER_PHASE_CYCLE;
        let coherent = (self.carrier_lag * Complex64::from_polar(1.0, -phase)).re;
        (coherent > MIN_CARRIER_COHERENCE * self.carrier_power).then_some((pos, dit))
    }

    pub(crate) fn noise(&self) -> f32 {
        self.noise
    }
}

/// Convert the raw bin's lower quartile to a coherent-window noise estimate.
/// AWGN mean is 1/ln(4/3) times the quartile. A pulse of this length
/// integrates noise from about a 375/dit Hz bandwidth.
pub(crate) fn pulse_noise(floor_power: f32, dit: usize) -> f32 {
    (floor_power * 16.0 / dit as f32).max(1e-18)
}
