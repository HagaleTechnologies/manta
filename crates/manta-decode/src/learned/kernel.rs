//! MAN-645 (D5, AC6): the CWN forward pass in safe, allocation-bounded
//! Rust. Two stride-2 convolutions over the five per-hop features, a
//! bidirectional GRU (PyTorch gate order r, z, n) over the quarter-rate
//! steps, and a linear head to the 48 CTC classes.
//!
//! Determinism is the contract: every reduction runs in a fixed order
//! (the big dot products through an eight-accumulator fixed-tree sum),
//! every activation is `crate::learned::math`'s `det_*`, and nothing
//! depends on the platform's libm. AC6 pins the logits of a fixed input
//! to one FNV-1a-64 constant, which the ubuntu, macOS and Windows CI
//! legs all enforce.

use crate::learned::ctc;
use crate::learned::features::window_features;
use crate::learned::math::{det_sigmoid, det_tanh};
use crate::learned::weights::MlwWeights;
use crate::learned::{Hop, ReadChar, Reader, Reading, ALPHABET};

/// One CWN shape: the two conv channel counts and the per-direction GRU
/// hidden size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CwnShape {
    pub c1: usize,
    pub c2: usize,
    pub hidden: usize,
}

impl CwnShape {
    /// The S shape: 31,280 parameters.
    pub const S: CwnShape = CwnShape {
        c1: 16,
        c2: 32,
        hidden: 48,
    };
    /// The M shape: 101,920 parameters.
    pub const M: CwnShape = CwnShape {
        c1: 32,
        c2: 48,
        hidden: 96,
    };
    /// The L shape: 376,944 parameters.
    pub const L: CwnShape = CwnShape {
        c1: 48,
        c2: 96,
        hidden: 192,
    };
    /// S, M and L, in order.
    pub const ALL: [CwnShape; 3] = [Self::S, Self::M, Self::L];
    /// The parameter count this shape's `.mlw` carries.
    pub fn param_count(self) -> usize {
        crate::learned::weights::param_count(self.c1 as u32, self.c2 as u32, self.hidden as u32)
    }
}

/// A shape bound beyond which `from_weights` refuses: a corrupt header
/// must not turn into a multi-gigabyte allocation.
const SHAPE_BOUND: u32 = 1024;

/// The trained model, ready to read windows.
#[derive(Debug, Clone)]
pub struct Model {
    shape: CwnShape,
    temperature: f32,
    conv1_w: Vec<f32>,
    conv1_b: Vec<f32>,
    conv2_w: Vec<f32>,
    conv2_b: Vec<f32>,
    /// The forward GRU direction's parameters.
    fwd: GruDir,
    /// The reverse GRU direction's parameters.
    rev: GruDir,
    head_w: Vec<f32>,
    head_b: Vec<f32>,
}

/// One GRU direction's parameters: the `.mlw` state_dict group
/// `gru.weight_ih_l<k>`, `weight_hh_l<k>`, `bias_ih_l<k>`, `bias_hh_l<k>`.
#[derive(Debug, Clone)]
struct GruDir {
    w_ih: Vec<f32>,
    w_hh: Vec<f32>,
    b_ih: Vec<f32>,
    b_hh: Vec<f32>,
}

/// The fixed-order eight-accumulator dot product (MAN-620 research D3):
/// eight round-robin accumulators over the bulk, a fixed pairwise tree,
/// then the remainder in order.
fn dot(a: &[f32], b: &[f32]) -> f32 {
    debug_assert_eq!(a.len(), b.len());
    let n = a.len();
    let mut acc = [0.0_f32; 8];
    let mut i = 0;
    while i + 8 <= n {
        for j in 0..8 {
            acc[j] += a[i + j] * b[i + j];
        }
        i += 8;
    }
    let t = [
        acc[0] + acc[1],
        acc[2] + acc[3],
        acc[4] + acc[5],
        acc[6] + acc[7],
    ];
    let u = [t[0] + t[1], t[2] + t[3]];
    let mut sum = u[0] + u[1];
    for k in i..n {
        sum += a[k] * b[k];
    }
    sum
}

/// One row of a row-major matrix with `cols` columns.
fn row(m: &[f32], i: usize, cols: usize) -> &[f32] {
    &m[i * cols..(i + 1) * cols]
}

/// `out_len` of a kernel-5, stride-2, pad-2 convolution over `t` steps.
fn conv_out_len(t: usize) -> usize {
    if t == 0 {
        0
    } else {
        (t - 1) / 2 + 1
    }
}

impl Model {
    /// Slices a validated [`MlwWeights`] into a model, refusing a bad
    /// temperature or an out-of-bound shape.
    pub fn from_weights(w: &MlwWeights) -> Result<Self, String> {
        let h = &w.header;
        for v in [h.c1, h.c2, h.hidden] {
            if v == 0 || v > SHAPE_BOUND {
                return Err(format!("implausible shape value {v} in the header"));
            }
        }
        if !(h.temperature.is_finite() && h.temperature > 0.0) {
            return Err("the header temperature must be finite and positive".into());
        }
        if h.alphabet != ALPHABET.join(" ") {
            return Err("the header alphabet does not match this build's tokens".into());
        }
        let shape = CwnShape {
            c1: h.c1 as usize,
            c2: h.c2 as usize,
            hidden: h.hidden as usize,
        };
        let mut p: &[f32] = &w.params;
        let mut take = |n: usize| -> Vec<f32> {
            let (out, rest) = p.split_at(n);
            p = rest;
            out.to_vec()
        };
        let (c1, c2, hi) = (shape.c1, shape.c2, shape.hidden);
        let conv1_w = take(5 * c1 * 5);
        let conv1_b = take(c1);
        let conv2_w = take(c2 * c1 * 5);
        let conv2_b = take(c2);
        let fwd = GruDir {
            w_ih: take(3 * hi * c2),
            w_hh: take(3 * hi * hi),
            b_ih: take(3 * hi),
            b_hh: take(3 * hi),
        };
        let rev = GruDir {
            w_ih: take(3 * hi * c2),
            w_hh: take(3 * hi * hi),
            b_ih: take(3 * hi),
            b_hh: take(3 * hi),
        };
        let head_w = take(48 * 2 * hi);
        let head_b = take(48);
        Ok(Model {
            shape,
            temperature: h.temperature,
            conv1_w,
            conv1_b,
            conv2_w,
            conv2_b,
            fwd,
            rev,
            head_w,
            head_b,
        })
    }

    /// The shape this model runs.
    pub fn shape(&self) -> CwnShape {
        self.shape
    }

    /// The CTC temperature from the header.
    pub fn temperature(&self) -> f32 {
        self.temperature
    }

    /// One stride-2, pad-2, kernel-5, ReLU convolution over a
    /// row-major `[t][cin]` input with a `[cout][cin][5]` weight.
    fn conv(
        &self,
        x: &[f32],
        t: usize,
        cin: usize,
        w: &[f32],
        cout: usize,
        b: &[f32],
    ) -> (Vec<f32>, usize) {
        let t_out = conv_out_len(t);
        let mut out = vec![0.0_f32; t_out * cout];
        for j in 0..t_out {
            for co in 0..cout {
                let mut acc = b[co];
                for tap in 0..5usize {
                    // Output j covers inputs 2j-2 .. 2j+2; the padding
                    // contributes zeros.
                    let pos = 2 * j + tap;
                    if pos >= 2 && pos - 2 < t {
                        let in_idx = pos - 2;
                        for ci in 0..cin {
                            acc += w[(co * cin + ci) * 5 + tap] * x[in_idx * cin + ci];
                        }
                    }
                }
                out[j * cout + co] = if acc < 0.0 { 0.0 } else { acc };
            }
        }
        (out, t_out)
    }

    /// One GRU step in PyTorch's gate order: r, z first, then
    /// `n = tanh(W_in x + b_in + r * (W_hn h + b_hn))`, then
    /// `h' = (1 - z) n + z h`. `scratch` is `2 * h` long: r then z.
    fn gru_step(
        &self,
        dir: &GruDir,
        x: &[f32],
        h_prev: &[f32],
        h_out: &mut [f32],
        scratch: &mut [f32],
    ) {
        let h = h_out.len();
        let cin = x.len();
        let (w_ih, w_hh, b_ih, b_hh) = (&dir.w_ih, &dir.w_hh, &dir.b_ih, &dir.b_hh);
        for j in 0..h {
            let r = det_sigmoid(
                dot(row(w_ih, j, cin), x) + dot(row(w_hh, j, h), h_prev) + (b_ih[j] + b_hh[j]),
            );
            let z = det_sigmoid(
                dot(row(w_ih, h + j, cin), x)
                    + dot(row(w_hh, h + j, h), h_prev)
                    + (b_ih[h + j] + b_hh[h + j]),
            );
            scratch[j] = r;
            scratch[h + j] = z;
        }
        for j in 0..h {
            let xpart = dot(row(w_ih, 2 * h + j, cin), x) + b_ih[2 * h + j];
            let hpart = dot(row(w_hh, 2 * h + j, h), h_prev) + b_hh[2 * h + j];
            let n = det_tanh(xpart + scratch[j] * hpart);
            let z = scratch[h + j];
            h_out[j] = (1.0 - z) * n + z * h_prev[j];
        }
    }

    /// The forward pass: per-hop features (`t * 5`, row-major) to CTC
    /// logits (`t2 * 48`, row-major), `t2 = conv_out_len(conv_out_len(t))`.
    /// Allocation is one buffer per stage, reused across steps; nothing
    /// is allocated per hop.
    pub fn forward(&self, feats: &[f32], t: usize) -> Vec<f32> {
        debug_assert_eq!(feats.len(), t * 5, "features must be t x 5");
        let (c1buf, t1) = self.conv(feats, t, 5, &self.conv1_w, self.shape.c1, &self.conv1_b);
        let (c2buf, t2) = self.conv(
            &c1buf,
            t1,
            self.shape.c1,
            &self.conv2_w,
            self.shape.c2,
            &self.conv2_b,
        );
        let h = self.shape.hidden;
        let c2 = self.shape.c2;
        let mut fwd = vec![0.0_f32; t2 * h];
        let mut bwd = vec![0.0_f32; t2 * h];
        let mut cur = vec![0.0_f32; h];
        let mut scratch = vec![0.0_f32; 2 * h];
        for step in 0..t2 {
            let x = &c2buf[step * c2..(step + 1) * c2];
            self.gru_step(
                &self.fwd,
                x,
                &cur,
                &mut fwd[step * h..(step + 1) * h],
                &mut scratch,
            );
            cur.copy_from_slice(&fwd[step * h..(step + 1) * h]);
        }
        cur.fill(0.0);
        for step in (0..t2).rev() {
            let x = &c2buf[step * c2..(step + 1) * c2];
            self.gru_step(
                &self.rev,
                x,
                &cur,
                &mut bwd[step * h..(step + 1) * h],
                &mut scratch,
            );
            cur.copy_from_slice(&bwd[step * h..(step + 1) * h]);
        }
        let mut logits = vec![0.0_f32; t2 * 48];
        let mut joined = vec![0.0_f32; 2 * h];
        for step in 0..t2 {
            joined[..h].copy_from_slice(&fwd[step * h..(step + 1) * h]);
            joined[h..].copy_from_slice(&bwd[step * h..(step + 1) * h]);
            for (class, out) in logits[step * 48..(step + 1) * 48].iter_mut().enumerate() {
                *out = dot(row(&self.head_w, class, 2 * h), &joined) + self.head_b[class];
            }
        }
        logits
    }

    /// Features to logits over a window of hops.
    pub fn logits(&self, hops: &[Hop]) -> Vec<f32> {
        let feats = window_features(hops);
        let t = hops.len();
        let mut flat = Vec::with_capacity(t * 5);
        for f in &feats {
            flat.extend_from_slice(f);
        }
        self.forward(&flat, t)
    }
}

impl Reader for Model {
    /// Reads a window: features, forward, greedy CTC, then each emitted
    /// character's hop (`4 * frame + 3`, clamped to the window) mapped to
    /// its `sample_ts`.
    fn read(&self, hops: &[Hop]) -> Reading {
        if hops.is_empty() {
            return Reading::default();
        }
        let logits = self.logits(hops);
        let t2 = logits.len() / 48;
        let frames: Vec<Vec<f32>> = (0..t2)
            .map(|i| logits[i * 48..(i + 1) * 48].to_vec())
            .collect();
        let raw = ctc::greedy(&frames, self.temperature);
        let last = hops.len() - 1;
        let mut chars = Vec::with_capacity(raw.len());
        for r in raw {
            let hop = (4 * r.frame + 3).min(last);
            chars.push(ReadChar {
                token: r.token,
                confidence: r.confidence,
                sample_ts: hops[hop].sample_ts,
            });
        }
        Reading { chars }
    }
}
