//! Transmitter Identification Information decoding from the null symbol
//! (EN 300 401 clause 14.8, transmission mode I).
//!
//! The TII signal consists of carrier pairs; both carriers of a pair carry the
//! same phase, so X[k] * conj(X[k+1]) accumulates coherently while noise does
//! not. The four 384 carrier blocks repeat the same comb/pattern and are summed.
//! Results are integrated over several frames before detection.
//!
//! Transmitters send TII in every other null symbol: the sums are kept by
//! parity, the products come from the parity with the codes, the noise (and
//! anything that is there in both, a spur or a carrier) from the other.
//! Results come every `integration` frames (1.5 s) from the last `window`
//! frames (25 s): a weak code needs the long sum, a scan the early results.
//! Each result has two passes: codes of any pattern at the full thresholds,
//! then, on the other combs, the patterns already found at lower ones (the
//! transmitters of one network mostly share a pattern).
//!
//! Some transmitters give the second carrier of a pair the phase of the phase
//! reference symbol on that carrier instead of the first one's: their products
//! turn by 0, 90 or 180 degrees from block to block and cancel in the sum
//! (a recording with eight or more transmitters: none found, each block alone
//! 10 to 12 dB over the noise). The products are summed both ways, and each
//! comb takes the way it comes out stronger.

use crate::consts::{prs_phase_quadrant, T_U};
use num_complex::Complex32;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

pub const PAIRS: usize = 192;

/// Frames left out after a retune or a loss of synchronisation. The frequency
/// tracking takes 0.4 of the error per frame, so a fractional offset of half a
/// carrier needs about ten frames to come under 3 Hz; before that each carrier
/// leaks into its neighbours, and a strong transmitter came out with the codes
/// of the combs beside its own (up to four on each side, 17 to 30 dB lower,
/// only in the first result after tuning; a recording moved by 3.4 kHz shows
/// it too).
pub const SETTLE_FRAMES: usize = 10;

/// 8 bit pattern (b0 = MSB) of TII main identifier 0..69.
pub fn tii_pattern(main: u8) -> u8 {
    let mut n = 0;
    for v in 0u16..256 {
        if v.count_ones() == 4 {
            if n == main {
                return v as u8;
            }
            n += 1;
        }
    }
    0
}

fn pattern_to_main(p: u8) -> Option<u8> {
    let mut n = 0;
    for v in 0u16..256 {
        if v.count_ones() == 4 {
            if v as u8 == p {
                return Some(n);
            }
            n += 1;
        }
    }
    None
}

#[derive(Clone, Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TiiCode {
    pub main: u8,
    pub sub: u8,
    /// Level relative to the strongest transmitter in dB (0 = strongest).
    pub level_db: f32,
    /// Absolute detection metric (for debugging / sorting).
    pub strength: f32,
    /// Ratio of the weakest pattern carrier over the noise level in dB.
    pub margin_db: f32,
    /// The transmitter's own SNR in dB, from its TII carriers: their power over
    /// the mean power of the null symbol, the scale of the multiplex SNR (which
    /// adds up all transmitters of a single frequency network, also those that
    /// send no TII). None where it was not measured (older DX recordings).
    pub snr_db: Option<f32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TiiMode {
    Sensitive,
    Reliable,
}

/// The sums of the null symbols of one parity: transmitters send TII in every
/// other null symbol (EN 300 401 14.8; measured 2026-12-15 on three networks:
/// a code's carriers 22-23 dB over the noise in one parity, at the noise in the
/// other), so the frames of one parity hold the codes and those of the other
/// the noise and the interferers alone, on the very same carriers.
#[derive(Clone)]
struct Half {
    acc: Vec<Complex32>,
    acc_own: Vec<Complex32>,
    /// Power of the first and of the second carrier of each pair (the four blocks).
    first: Vec<f64>,
    second: Vec<f64>,
    null_power: f64,
    frames: usize,
}

impl Half {
    fn new() -> Self {
        let zero = Complex32::new(0.0, 0.0);
        Half {
            acc: vec![zero; 4 * PAIRS],
            acc_own: vec![zero; 4 * PAIRS],
            first: vec![0.0; PAIRS],
            second: vec![0.0; PAIRS],
            null_power: 0.0,
            frames: 0,
        }
    }

    fn add(&mut self, o: &Half) {
        self.acc.iter_mut().zip(&o.acc).for_each(|(a, b)| *a += b);
        self.acc_own.iter_mut().zip(&o.acc_own).for_each(|(a, b)| *a += b);
        self.first.iter_mut().zip(&o.first).for_each(|(a, b)| *a += b);
        self.second.iter_mut().zip(&o.second).for_each(|(a, b)| *a += b);
        self.null_power += o.null_power;
        self.frames += o.frames;
    }

    /// Mean power of all the pair carriers per frame (the TII parity has more).
    fn power(&self) -> f64 {
        (self.first.iter().sum::<f64>() + self.second.iter().sum::<f64>()) / self.frames.max(1) as f64
    }
}

/// The sums of one stretch of `integration` frames (see `TiiDecoder`), by parity.
struct Stretch {
    halves: [Half; 2],
}

/// A gain change of the receiver (a gain search after tuning, its AGC moving
/// far): a step inside a null symbol smears its carriers into others, and the
/// long window kept the codes of no transmitter so made for many results (on
/// air 2026-12-16: one 9 s after a retune, during the gain search). The server
/// tells (RxCommand::TiiGainChanged, steps of 3 dB or more): the window starts
/// again. Frames left out after a gain change.
const GAIN_SETTLE: usize = 4;

/// What the frames without codes hold well over their noise (spurs, a
/// carrier of analogue TV) is taken off the code frames' pair: only the
/// excess over this many times the noise, so a pair's noise stays as it is
/// (taking off all of it cost 1 dB of sensitivity in a test of weak codes).
const EXCESS: f32 = 2.0;

/// Frames a result is summed over (about 25 s, half of them with the codes):
/// the noise of the summed pair products grows with the square root of the
/// frames, a code with the frames. Measured on 18 recordings (2026-12-15),
/// codes of the transmitter list per result: 16 frames 1.86, 64 frames 2.65,
/// 256 frames 2.95, 256 by parity 3.16; no code of no transmitter in any.
pub const WINDOW: usize = 256;

pub struct TiiDecoder {
    /// The sums of the frames since the last result, by parity: pair products
    /// per block and pair (block * PAIRS + pair), the same with the phase
    /// reference difference of each pair taken out (the second carrier with a
    /// phase of its own), carrier powers.
    cur: [Half; 2],
    /// Parity of the next frame.
    parity: usize,
    /// The codes of the last result: a code is told when two results in a
    /// row have it (one result alone: a moment of interference).
    prev: Vec<(u8, u8)>,
    /// That difference, per block and pair (block * PAIRS + pair).
    turn: Vec<Complex32>,
    frames: usize,
    /// The last stretches, the window of a result (`WINDOW` frames at most).
    past: VecDeque<Stretch>,
    /// Frames still to leave out (`SETTLE_FRAMES` after a restart).
    settle: usize,
    /// Frames between results.
    pub integration: usize,
    /// Frames a result is summed over (a multiple of `integration`, rounded up).
    pub window: usize,
    pub mode: TiiMode,
    /// Last integrated pair magnitudes (192 values), for the spectrum plot.
    pub last_pairs: Vec<f32>,
}

impl Default for TiiDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl TiiDecoder {
    pub fn new() -> Self {
        // (carriers of the blocks: -768, -384, 1, 385; a quadrant of pi/2 each)
        let turn = [-768i32, -384, 1, 385]
            .iter()
            .flat_map(|&k| (0..PAIRS as i32).map(move |i| k + 2 * i))
            .map(|k| match (prs_phase_quadrant(k) - prs_phase_quadrant(k + 1)) & 3 {
                0 => Complex32::new(1.0, 0.0),
                1 => Complex32::new(0.0, -1.0),
                2 => Complex32::new(-1.0, 0.0),
                _ => Complex32::new(0.0, 1.0),
            })
            .collect();
        TiiDecoder {
            cur: [Half::new(), Half::new()],
            parity: 0,
            prev: Vec::new(),
            turn,
            frames: 0,
            past: VecDeque::new(),
            settle: SETTLE_FRAMES,
            integration: 16,
            window: WINDOW,
            mode: TiiMode::Sensitive,
            last_pairs: vec![0.0; PAIRS],
        }
    }

    pub fn reset(&mut self) {
        self.past.clear();
        self.clear_stretch();
        self.prev.clear();
    }

    fn clear_stretch(&mut self) {
        self.cur = [Half::new(), Half::new()];
        self.frames = 0;
    }

    /// The tuner's gain changed: what was summed goes, a few frames are left out.
    /// The codes of the last result still confirm the next one: the same
    /// signal, and no result without its transmitters (with the AGC stepping
    /// every half a minute, the list went empty as often).
    pub fn gain_changed(&mut self) {
        self.past.clear();
        self.clear_stretch();
        self.settle = self.settle.max(GAIN_SETTLE);
    }

    /// Another signal (a retune, synchronisation regained): the frames of the
    /// next moments are left out until the frequency has settled.
    pub fn restart(&mut self) {
        self.reset();
        self.settle = SETTLE_FRAMES;
    }

    /// Feed the FFT of a null symbol; returns detected codes after each integration period.
    pub fn push(&mut self, null_fft: &[Complex32]) -> Option<Vec<TiiCode>> {
        debug_assert_eq!(null_fft.len(), T_U);
        if self.settle > 0 {
            self.settle -= 1;
            return None;
        }
        const STARTS: [usize; 4] = [T_U - 768, T_U - 384, 1, 385];
        let h = &mut self.cur[self.parity];
        for (j, &k) in STARTS.iter().enumerate() {
            for i in 0..PAIRS {
                let (a, b) = (null_fft[k + 2 * i], null_fft[k + 2 * i + 1]);
                let p = a * b.conj();
                h.acc[j * PAIRS + i] += p;
                h.acc_own[j * PAIRS + i] += p * self.turn[j * PAIRS + i];
                h.first[i] += a.norm_sqr() as f64;
                h.second[i] += b.norm_sqr() as f64;
            }
        }
        // (the four blocks are the 1536 active carriers)
        let pw: f64 = STARTS.iter().flat_map(|&k| null_fft[k..k + 384].iter()).map(|c| c.norm_sqr() as f64).sum();
        h.null_power += pw / (4.0 * 384.0);
        h.frames += 1;
        self.parity ^= 1;
        self.frames += 1;
        if self.frames < self.integration {
            return None;
        }
        // the stretch joins the window, the oldest leaves it (after a restart the
        // window grows: early results from fewer frames, for a scan)
        let halves = std::mem::replace(&mut self.cur, [Half::new(), Half::new()]);
        self.past.push_back(Stretch { halves });
        self.clear_stretch();
        let keep = self.window.div_ceil(self.integration.max(1)).max(1);
        while self.past.len() > keep {
            self.past.pop_front();
        }
        let mut tot = [Half::new(), Half::new()];
        for st in &self.past {
            tot[0].add(&st.halves[0]);
            tot[1].add(&st.halves[1]);
        }
        // the parity with the codes: more power on the pair carriers
        let [a, b] = tot;
        let (on, off) = if a.power() >= b.power() { (a, b) } else { (b, a) };
        let frames = on.frames;
        // magnitude rather than the real part: the absolute phase of a pair depends
        // on the FFT window position inside the null symbol
        let summed =
            |acc: &[Complex32]| -> Vec<f32> { (0..PAIRS).map(|i| (0..4).map(|j| acc[j * PAIRS + i]).sum::<Complex32>().norm()).collect() };
        let median = |v: &[f32]| -> f32 {
            let mut s = v.to_vec();
            s.sort_by(|a, b| a.total_cmp(b));
            s[PAIRS / 2].max(1e-12)
        };
        let (mut mags, mut mags_own) = (summed(&on.acc), summed(&on.acc_own));
        // noise from the frames without codes (no code lifts their median), and
        // what those frames hold well over it (spurs, a carrier of analogue TV)
        // taken off: only the excess, the noise of a pair stays as it is
        let (m, mo) = (summed(&off.acc), summed(&off.acc_own));
        let (noise, noise_own) = (median(&m), median(&mo));
        let take = |v: &mut [f32], off: &[f32], noise: f32| {
            v.iter_mut().zip(off).for_each(|(a, b)| *a = (*a - (b - EXCESS * noise).max(0.0)).max(0.0))
        };
        take(&mut mags, &m, noise);
        take(&mut mags_own, &mo, noise_own);
        // the carrier powers of the code frames less those of the others, per frame
        let per = |v: f64, h: &Half| v / h.frames.max(1) as f64;
        let sym: Vec<(f32, f32)> = (0..PAIRS)
            .map(|i| ((per(on.first[i], &on) - per(off.first[i], &off)) as f32, (per(on.second[i], &on) - per(off.second[i], &off)) as f32))
            .collect();
        // (the noise of a pair's power excess: most pairs carry none, the median
        // deviation of all of them)
        let spread = {
            let mut e: Vec<f32> = sym.iter().map(|(a, b)| a + b).collect();
            e.sort_by(|a, b| a.total_cmp(b));
            let mid = e[PAIRS / 2];
            let mut dev: Vec<f32> = e.iter().map(|v| (v - mid).abs()).collect();
            dev.sort_by(|a, b| a.total_cmp(b));
            1.4826 * dev[PAIRS / 2]
        };
        let blocks: Vec<f32> = on.acc.iter().map(|c| c.norm()).collect();
        let blocks_own: Vec<f32> = on.acc_own.iter().map(|c| c.norm()).collect();
        self.last_pairs = mags.iter().zip(&mags_own).map(|(a, b)| a.max(*b) / frames.max(1) as f32).collect();
        // (per carrier, averaged over the blocks and frames)
        let n = (8 * frames.max(1)) as f64;
        let carriers: Vec<f32> = on.first.iter().zip(&on.second).map(|(a, b)| ((a + b) / n) as f32).collect();
        let null_mean = (on.null_power / frames.max(1) as f64) as f32;
        // (a comb gives one code: the stronger of the two ways)
        let mut codes = Vec::new();
        let merge = |codes: &mut Vec<TiiCode>, found: Vec<TiiCode>| {
            for c in found {
                match codes.iter_mut().find(|x| x.sub == c.sub) {
                    Some(x) if x.strength >= c.strength => {}
                    Some(x) => *x = c,
                    None => codes.push(c),
                }
            }
        };
        merge(&mut codes, self.detect(&mags, &blocks, noise, &sym, spread));
        merge(&mut codes, self.detect(&mags_own, &blocks_own, noise_own, &sym, spread));
        // the patterns found, on the combs still free, at the lower thresholds
        let mut mains: Vec<u8> = codes.iter().map(|c| c.main).collect();
        mains.sort_unstable();
        mains.dedup();
        if !mains.is_empty() {
            let mut known = Vec::new();
            merge(&mut known, self.detect_known(&mags, &blocks, &mains, noise, &sym, spread));
            merge(&mut known, self.detect_known(&mags_own, &blocks_own, &mains, noise_own, &sym, spread));
            for c in known {
                if !codes.iter().any(|x| x.sub == c.sub) {
                    codes.push(c);
                }
            }
        }
        drop_leakage(&mut codes);
        if let Some(max) = codes.iter().map(|c| c.strength).reduce(f32::max) {
            for c in codes.iter_mut() {
                c.level_db = 10.0 * (c.strength / max).log10();
            }
        }
        codes.sort_by(|a, b| b.strength.total_cmp(&a.strength));
        // (told once the result before had it too)
        let now: Vec<(u8, u8)> = codes.iter().map(|c| (c.main, c.sub)).collect();
        codes.retain(|c| self.prev.contains(&(c.main, c.sub)));
        self.prev = now;
        for c in codes.iter_mut() {
            c.snr_db = own_snr(c.main, c.sub, &carriers, null_mean);
        }
        Some(codes)
    }

    /// No other group of the comb carries power like the code's: the power of
    /// a pair (code frames less the others) does not depend on how a
    /// transmitter phases the second carrier, the pair products do. Two
    /// transmitters of one comb light up to eight groups; the products of the
    /// way that does not fit them come out at random levels, and four of the
    /// lit groups could pass as a code of neither (measured: two codes of one
    /// comb at the same level gave a third in every result).
    fn occupancy_fits(sym: &[(f32, f32)], spread: f32, comb: usize, groups: &[usize]) -> bool {
        if spread <= 0.0 {
            return true;
        }
        let e = |b: usize| {
            let (a, c) = sym[comb + 24 * b];
            a + c
        };
        let weakest = groups.iter().map(|&b| e(b)).fold(f32::MAX, f32::min);
        let limit = (0.5 * weakest).max(4.0 * spread);
        (0..8).filter(|b| !groups.contains(b)).all(|b| e(b) < limit)
    }

    /// Whether the pairs `groups` of `comb` come from the four blocks as a
    /// code's do (see `ONE_BLOCK`).
    fn blocks_alike(blocks: &[f32], comb: usize, groups: &[usize]) -> bool {
        // (the block bringing the most of each pair, and its share)
        let shares: Vec<(usize, f32)> = groups
            .iter()
            .map(|&b| {
                let m = [0, 1, 2, 3].map(|j| blocks[j * PAIRS + comb + 24 * b]);
                let (j, top) = m.iter().enumerate().fold((0, 0.0f32), |a, (j, &x)| if x > a.1 { (j, x) } else { a });
                (j, top / m.iter().sum::<f32>().max(1e-12))
            })
            .collect();
        let apart = shares.iter().any(|a| a.1 > ONE_BLOCK && shares.iter().any(|b| b.1 > ONE_BLOCK && b.0 != a.0));
        !apart && !shares.iter().any(|s| s.1 > SPUR)
    }

    /// The second pass: the patterns `mains` already found, on every comb, at
    /// the lower thresholds. A pattern given in advance is one of 70 fewer
    /// guesses: noise passing a known one's four carriers is rare where it
    /// often makes some pattern of the 70 (measured: lower thresholds for every
    /// pattern gave codes of no transmitter in 8 % of results, mostly a wrong
    /// pattern on the comb of a weak real code).
    fn detect_known(&self, mags: &[f32], blocks: &[f32], mains: &[u8], noise: f32, sym: &[(f32, f32)], spread: f32) -> Vec<TiiCode> {
        let (min_ratio, min_gap) = match self.mode {
            TiiMode::Sensitive => (2.0, 1.3),
            TiiMode::Reliable => (4.0, 1.8),
        };
        let mut found: Vec<TiiCode> = Vec::new();
        for comb in 0..24usize {
            let v: Vec<f32> = (0..8).map(|b| mags[comb + 24 * b]).collect();
            for &main in mains {
                let pattern = tii_pattern(main);
                let (ins, outs): (Vec<usize>, Vec<usize>) = (0..8).partition(|b| pattern & (0x80 >> b) != 0);
                let weakest = ins.iter().map(|&b| v[b]).fold(f32::MAX, f32::min);
                let strongest = ins.iter().map(|&b| v[b]).fold(0.0, f32::max);
                let other = outs.iter().map(|&b| v[b]).fold(0.0, f32::max);
                if weakest < min_ratio * noise || weakest < min_gap * other.max(noise) || strongest > SPREAD * weakest {
                    continue;
                }
                if !Self::blocks_alike(blocks, comb, &ins) || !Self::occupancy_fits(sym, spread, comb, &ins) {
                    continue;
                }
                let strength = ins.iter().map(|&b| v[b]).sum::<f32>() / 4.0;
                if found.iter().any(|c| c.sub as usize == comb && c.strength >= strength) {
                    continue;
                }
                found.retain(|c| c.sub as usize != comb);
                found.push(TiiCode {
                    main,
                    sub: comb as u8,
                    level_db: 0.0,
                    strength,
                    margin_db: 10.0 * (weakest / noise).log10(),
                    snr_db: None,
                });
            }
        }
        found
    }

    /// `blocks`: the magnitudes of each block (block * PAIRS + pair) that `mags` sums.
    fn detect(&self, mags: &[f32], blocks: &[f32], noise: f32, sym: &[(f32, f32)], spread: f32) -> Vec<TiiCode> {
        let (min_ratio, min_gap) = match self.mode {
            // (measured 2026-12-15: by parity, 3.0/1.5 found a code 20 dB under
            // the local one in every result, 4.0/1.8 in 70 %, neither a false code)
            TiiMode::Sensitive => (3.0, 1.5),
            TiiMode::Reliable => (8.0, 3.0),
        };
        let mut found = Vec::new();
        for comb in 0..24usize {
            let v: Vec<f32> = (0..8).map(|b| mags[comb + 24 * b]).collect();
            let mut idx: Vec<usize> = (0..8).collect();
            idx.sort_by(|&a, &b| v[b].total_cmp(&v[a]));
            let fourth = v[idx[3]];
            let fifth = v[idx[4]];
            if fourth < min_ratio * noise || fourth < min_gap * fifth.max(noise) || v[idx[0]] > SPREAD * fourth {
                continue;
            }
            if !Self::blocks_alike(blocks, comb, &idx[..4]) || !Self::occupancy_fits(sym, spread, comb, &idx[..4]) {
                continue;
            }
            let mut pattern = 0u8;
            for &b in &idx[..4] {
                pattern |= 0x80 >> b;
            }
            if let Some(main) = pattern_to_main(pattern) {
                let strength: f32 = idx[..4].iter().map(|&b| v[b]).sum::<f32>() / 4.0;
                found.push(TiiCode {
                    main,
                    sub: comb as u8,
                    level_db: 0.0,
                    strength,
                    margin_db: 10.0 * (fourth / noise).log10(),
                    snr_db: None,
                });
            }
        }
        if let Some(max) = found.iter().map(|c| c.strength).reduce(f32::max) {
            for c in found.iter_mut() {
                c.level_db = 10.0 * (c.strength / max).log10();
            }
        }
        found.sort_by(|a, b| b.strength.total_cmp(&a.strength));
        found
    }
}

/// The four carriers of a code are within this of each other (summed pair
/// products: a power, 6 dB). Four that are not are of two transmitters of one
/// comb: a strong code with a carrier faded and a weak carrier of another in
/// its place made up the code of a transmitter elsewhere (one 587 km away
/// beside a dozen within 100 km). Measured on air (one site, six codes of three
/// multiplexes over 90 s, 2026-11-29): at most 2.9.
const SPREAD: f32 = 4.0;

/// A code's pairs repeat in the four blocks; spurs, the LO and narrow
/// interferers of a receiver are each in one. A receiver with such in its null
/// symbol made up codes in a third of its results from a transmitter sending
/// no TII, each pair of them 0.86 to 1.0 of its level from one block, not the
/// same one for all four (2026-11-29). Codes on air (four recordings, eight
/// codes, 369 results): a block fading takes all the pairs of a code alike,
/// never two pairs over 0.5 from different blocks, no pair over 0.88 from one.
/// So: no code with two pairs over `ONE_BLOCK` from different blocks, or one
/// over `SPUR`.
const ONE_BLOCK: f32 = 0.6;
const SPUR: f32 = 0.95;

/// A code at least `LEAK_DB` weaker than another within `LEAK_COMBS` combs of
/// it is made of that one's carriers: leakage of a strong local into the combs
/// beside its own (a frequency error, distortion in a transmitter), 17 to 35
/// dB under it on air (2026-12-09: a recording near a transmitter gave
/// six such codes, none of a transmitter, in the combs next to its own, one
/// or two away, each of another pattern). Not further: a real transmitter
/// three combs from one 20 to 25 dB stronger came out as leakage at four. Not
/// of the same pattern: a network numbers its transmitters on neighbouring
/// combs, and one 20 dB under its neighbour was taken for leakage (on air
/// 2026-12-15).
const LEAK_DB: f32 = 20.0;
const LEAK_COMBS: i32 = 2;

fn drop_leakage(codes: &mut Vec<TiiCode>) {
    let strong: Vec<(i32, u8, f32)> = codes.iter().map(|c| (c.sub as i32, c.main, c.strength)).collect();
    let factor = 10f32.powf(LEAK_DB / 10.0);
    codes.retain(|c| {
        let comb = c.sub as i32;
        !strong.iter().any(|&(s, m, st)| s != comb && m != c.main && (s - comb).abs() <= LEAK_COMBS && st >= factor * c.strength)
    });
}

/// Power of a TII carrier over a data carrier of the same transmitter, in dB.
/// Measured: two recordings of different networks (one transmitter, and one
/// strong with two weak) and one of them with added noise from 20 to 7 dB SNR,
/// against the multiplex SNR: 3.0 to 3.7 dB lower, the same at every level.
pub const TII_CARRIER_DB: f32 = -3.0;

/// A transmitter's own SNR from its TII carriers: their mean power (the pairs
/// of its pattern) less the noise there (the median pair: most pairs are
/// unused), over the mean power of the null symbol. Power rather than the
/// coherent pair sums of the detection: those lose part of the signal where
/// the channel phase drifts, and the loss depends on the channel.
fn own_snr(main: u8, sub: u8, carriers: &[f32], null_mean: f32) -> Option<f32> {
    if null_mean <= 0.0 || sub >= 24 {
        return None;
    }
    let pattern = tii_pattern(main);
    let own: f32 = (0..8).filter(|b| pattern & (0x80 >> b) != 0).map(|b| carriers[sub as usize + 24 * b]).sum::<f32>() / 4.0;
    let mut sorted = carriers.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let carrier = own - sorted[PAIRS / 2];
    if carrier <= 0.0 {
        return None;
    }
    let snr = 10.0 * (carrier / null_mean).log10() - TII_CARRIER_DB;
    Some(snr.clamp(-20.0, 60.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns() {
        assert_eq!(tii_pattern(0), 0b0000_1111);
        assert_eq!(tii_pattern(1), 0b0001_0111);
        assert_eq!(tii_pattern(69), 0b1111_0000);
        for m in 0..70 {
            assert_eq!(pattern_to_main(tii_pattern(m)), Some(m));
        }
    }

    /// After a restart the first frames are left out: a result only after
    /// the settling and a whole integration period.
    #[test]
    fn frames_after_a_restart_left_out() {
        let fft = vec![Complex32::new(1.0, 0.0); T_U];
        let mut dec = TiiDecoder::new();
        for _ in 0..3 {
            dec.push(&fft);
        }
        dec.restart();
        for i in 0..SETTLE_FRAMES + dec.integration - 1 {
            assert!(dec.push(&fft).is_none(), "a result at frame {i}");
        }
        assert!(dec.push(&fft).is_some());
    }

    /// Null symbols with one code over unit noise, its pairs as `own` says:
    /// the second carrier with the phase reference phase of its own carrier,
    /// else with that of the first; a phase of the frame and a delay over all.
    fn code_frames(main: u8, sub: usize, power: f32, own: bool, frames: usize) -> Option<Vec<TiiCode>> {
        let mut seed = 0x9e37_79b9u64;
        let mut uniform = move || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            ((seed >> 11) as f64 / (1u64 << 53) as f64).max(1e-12)
        };
        let tau = std::f32::consts::TAU;
        let mut dec = TiiDecoder::new();
        let mut codes = None;
        for f in 0..SETTLE_FRAMES + frames {
            let mut fft = vec![Complex32::new(0.0, 0.0); T_U];
            let frame = (tau as f64 * uniform()) as f32;
            for (j, k0) in [-768i32, -384, 1, 385].into_iter().enumerate() {
                let bin0 = [T_U - 768, T_U - 384, 1, 385][j];
                for bin in bin0..bin0 + 384 {
                    let (r, ph) = ((-uniform().ln()).sqrt() as f32, (tau as f64 * uniform()) as f32);
                    fft[bin] = Complex32::from_polar(r, ph);
                }
                // (TII in every other null symbol, as transmitters send it)
                for b in (0..8).filter(|b| f % 2 == 0 && tii_pattern(main) & (0x80 >> b) != 0) {
                    let i = sub + 24 * b;
                    let k = k0 + 2 * i as i32;
                    let phase = |q: i32| q as f32 * std::f32::consts::FRAC_PI_2;
                    let second = if own { prs_phase_quadrant(k + 1) } else { prs_phase_quadrant(k) };
                    // (a delay of 12 samples: the phase turns from carrier to carrier)
                    let delay = |k: i32| -tau * 12.0 * k as f32 / T_U as f32;
                    fft[bin0 + 2 * i] += Complex32::from_polar(power.sqrt(), frame + phase(prs_phase_quadrant(k)) + delay(k));
                    fft[bin0 + 2 * i + 1] += Complex32::from_polar(power.sqrt(), frame + phase(second) + delay(k + 1));
                }
            }
            codes = dec.push(&fft).or(codes);
        }
        codes
    }

    /// Null symbols with several codes (main, comb, power) over unit noise, every
    /// result in turn.
    fn codes_results(codes: &[(u8, usize, f32)], frames: usize) -> Vec<Vec<TiiCode>> {
        codes_results_with(codes, frames, &[])
    }

    /// The same, with gain changes before the given frames.
    fn codes_results_with(codes: &[(u8, usize, f32)], frames: usize, gain_changes: &[usize]) -> Vec<Vec<TiiCode>> {
        let mut seed = 0x51ed_270bu64;
        let mut uniform = move || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            ((seed >> 11) as f64 / (1u64 << 53) as f64).max(1e-12)
        };
        let tau = std::f32::consts::TAU;
        let mut dec = TiiDecoder::new();
        let mut out = Vec::new();
        for f in 0..SETTLE_FRAMES + frames {
            if f >= SETTLE_FRAMES && gain_changes.contains(&(f - SETTLE_FRAMES)) {
                dec.gain_changed();
            }
            let mut fft = vec![Complex32::new(0.0, 0.0); T_U];
            for (j, k0) in [-768i32, -384, 1, 385].into_iter().enumerate() {
                let bin0 = [T_U - 768, T_U - 384, 1, 385][j];
                for bin in bin0..bin0 + 384 {
                    let (r, ph) = ((-uniform().ln()).sqrt() as f32, (tau as f64 * uniform()) as f32);
                    fft[bin] = Complex32::from_polar(r, ph);
                }
                for &(main, sub, power) in codes.iter().filter(|_| f % 2 == 0) {
                    let frame = (tau as f64 * uniform()) as f32;
                    for b in (0..8).filter(|b| tii_pattern(main) & (0x80 >> b) != 0) {
                        let i = sub + 24 * b;
                        let k = k0 + 2 * i as i32;
                        let phase = prs_phase_quadrant(k) as f32 * std::f32::consts::FRAC_PI_2;
                        fft[bin0 + 2 * i] += Complex32::from_polar(power.sqrt(), frame + phase);
                        fft[bin0 + 2 * i + 1] += Complex32::from_polar(power.sqrt(), frame + phase);
                    }
                }
            }
            if let Some(c) = dec.push(&fft) {
                out.push(c);
            }
        }
        out
    }

    /// A code power over unit noise found by the full window, not by 16 frames.
    const WEAK: f32 = 0.2;

    fn has(codes: &[TiiCode], main: u8, sub: u8) -> bool {
        codes.iter().any(|c| c.main == main && c.sub == sub)
    }

    /// Results come every 16 frames, from the last 64: a code too weak for
    /// the first result (16 frames) comes out once the window is full.
    #[test]
    fn a_weak_code_comes_out_of_the_longer_window() {
        let results = codes_results(&[(37, 6, WEAK)], WINDOW);
        assert_eq!(results.len(), WINDOW / 16);
        assert!(!has(&results[0], 37, 6), "16 frames: {:?}", results[0]);
        assert!(has(results.last().unwrap(), 37, 6), "full window: {:?}", results.last());
    }

    /// A weak code of a pattern found already (another transmitter of the
    /// network) comes out at the lower thresholds of the second pass; one as
    /// weak of a pattern not found stays out.
    #[test]
    fn a_weak_code_of_a_known_pattern_comes_out() {
        let dec = TiiDecoder::new();
        let mut mags = vec![1.0f32; PAIRS];
        for (main, sub) in [(6u8, 2usize), (45, 10)] {
            for b in (0..8).filter(|b| tii_pattern(main) & (0x80 >> b) != 0) {
                mags[sub + 24 * b] = 2.5;
            }
        }
        let flat = [(1.0, 1.0); PAIRS];
        assert!(dec.detect(&mags, &even(&mags), 1.0, &flat, 0.0).is_empty(), "under the first pass");
        let found: Vec<(u8, u8)> = dec.detect_known(&mags, &even(&mags), &[6], 1.0, &flat, 0.0).iter().map(|c| (c.main, c.sub)).collect();
        assert_eq!(found, vec![(6, 2)]);
    }

    /// A gain change throws the window away and leaves a few frames out.
    #[test]
    fn a_gain_change_starts_the_window_again() {
        let frame = vec![Complex32::new(1.0, 0.0); T_U];
        let mut dec = TiiDecoder::new();
        for _ in 0..SETTLE_FRAMES + 40 {
            dec.push(&frame);
        }
        assert_eq!(dec.past.len(), 2);
        dec.gain_changed();
        assert!(dec.past.is_empty() && dec.frames == 0);
        for i in 0..GAIN_SETTLE + dec.integration - 1 {
            assert!(dec.push(&frame).is_none(), "a result at frame {i}");
        }
        assert!(dec.push(&frame).is_some());
    }

    /// After a gain change no result comes out empty: the codes of the
    /// result before confirm the first one after it.
    #[test]
    fn a_gain_change_leaves_no_empty_result() {
        let results = codes_results_with(&[(4, 5, 4.0)], 128, &[64, 100]);
        assert!(results.len() >= 6);
        for (i, r) in results.iter().enumerate().skip(1) {
            assert!(has(r, 4, 5), "result {i}: {r:?}");
        }
    }

    /// Two transmitters of one comb at the same level: no code of a third
    /// pattern made of their groups.
    #[test]
    fn two_codes_of_one_comb_make_no_third() {
        let results = codes_results(&[(23, 4, 3.0), (30, 9, 1.0), (41, 9, 1.0)], WINDOW);
        for r in &results {
            assert!(r.iter().all(|c| c.sub != 9 || c.main == 30 || c.main == 41), "{r:?}");
        }
    }

    /// Codes far under a strong one beside it are its leakage; one as weak
    /// further away stays.
    #[test]
    fn leakage_beside_a_strong_code_is_dropped() {
        let code = |main: u8, sub: u8, strength: f32| TiiCode { main, sub, level_db: 0.0, strength, margin_db: 0.0, snr_db: None };
        let mut codes = vec![
            code(12, 19, 1000.0),
            code(34, 18, 4.0),
            code(22, 21, 4.0),
            code(14, 22, 4.0),
            code(6, 2, 4.0),
            code(12, 17, 50.0),
            code(12, 20, 4.0),
        ];
        drop_leakage(&mut codes);
        let left: Vec<(u8, u8)> = codes.iter().map(|c| (c.main, c.sub)).collect();
        // (12-20: the same network beside it, not its leakage)
        assert_eq!(left, vec![(12, 19), (14, 22), (6, 2), (12, 17), (12, 20)]);
    }

    /// Both ways of giving the second carrier of a pair its phase are found.
    #[test]
    fn a_code_with_either_phase_of_the_second_carrier() {
        for own in [false, true] {
            let codes = code_frames(37, 6, 1.5, own, 32).expect("a result");
            assert_eq!(codes.len(), 1, "own {own}: {codes:?}");
            assert_eq!((codes[0].main, codes[0].sub), (37, 6), "own {own}");
        }
    }

    /// A strong code with a carrier faded and a weak carrier of another
    /// transmitter of its comb in its place: not the code of those four. One
    /// whose carriers differ as much as measured on air stays.
    #[test]
    fn a_weak_carrier_of_another_transmitter_makes_no_code() {
        let mut dec = TiiDecoder::new();
        dec.mode = TiiMode::Sensitive;
        let carriers = |main: u8| (0..8usize).filter(move |b| tii_pattern(main) & (0x80 >> b) != 0);
        let mut mags = vec![1.0f32; PAIRS];
        for b in carriers(9) {
            mags[1 + 24 * b] = 30.0;
        }
        // (code 9 is 0011_0011: its last carrier faded, the first of another)
        mags[1 + 24 * 7] = 1.0;
        mags[1] = 5.0;
        assert!(dec.detect(&mags, &even(&mags), med(&mags), &[(1.0, 1.0); PAIRS], 0.0).is_empty());
        for (n, b) in carriers(52).enumerate() {
            mags[2 + 24 * b] = [100.0, 290.0, 150.0, 200.0][n];
        }
        let codes: Vec<(u8, u8)> =
            dec.detect(&mags, &even(&mags), med(&mags), &[(1.0, 1.0); PAIRS], 0.0).iter().map(|c| (c.main, c.sub)).collect();
        assert_eq!(codes, vec![(52, 2)]);
    }

    fn med(v: &[f32]) -> f32 {
        let mut s = v.to_vec();
        s.sort_by(|a, b| a.total_cmp(b));
        s[PAIRS / 2]
    }

    /// Pair magnitudes as four blocks of a quarter each.
    fn even(mags: &[f32]) -> Vec<f32> {
        (0..4).flat_map(|_| mags.iter().map(|m| m / 4.0)).collect()
    }

    /// The pairs of a comb from one block each, not the same one (spurs and
    /// interferers of a receiver), or one of them a spur: no code. A code from
    /// one block faded, or the same level over the four blocks: a code.
    #[test]
    fn pairs_from_one_block_each_make_no_code() {
        let dec = TiiDecoder::new();
        let mut mags = vec![1.0f32; PAIRS];
        let carriers: Vec<usize> = (0..8).filter(|b| tii_pattern(1) & (0x80 >> b) != 0).collect();
        for (n, &b) in carriers.iter().enumerate() {
            mags[15 + 24 * b] = if n == 2 { 40.0 } else { 12.0 };
        }
        let found = |blocks: &[f32]| -> Vec<(u8, u8)> {
            dec.detect(&mags, blocks, med(&mags), &[(1.0, 1.0); PAIRS], 0.0).iter().map(|c| (c.main, c.sub)).collect()
        };
        let with = |weights: &[[f32; 4]]| -> Vec<f32> {
            let mut blocks = even(&mags);
            for (&b, w) in carriers.iter().zip(weights) {
                let i = 15 + 24 * b;
                let sum: f32 = w.iter().sum();
                for j in 0..4 {
                    blocks[j * PAIRS + i] = mags[i] * w[j] / sum;
                }
            }
            blocks
        };
        assert_eq!(found(&even(&mags)), vec![(1, 15)]);
        // a spur in block 1 on one of them
        let spur = [1.0, 1.0, 1.0, 1.0];
        assert!(found(&with(&[spur, spur, [0.5, 40.0, 0.5, 0.5], spur])).is_empty());
        // two from block 0, two from block 1
        let (b0, b1) = ([8.0, 1.0, 1.0, 1.0], [1.0, 8.0, 1.0, 1.0]);
        assert!(found(&with(&[b0, b0, b1, b1])).is_empty());
        // all from block 3 (the others faded)
        let b3 = [1.0, 1.0, 1.0, 12.0];
        assert_eq!(found(&with(&[b3, b3, b3, b3])), vec![(1, 15)]);
    }

    /// A code at a known carrier power over noise comes out with its own SNR.
    #[test]
    fn own_snr_of_a_code() {
        let mut seed = 0x1234_5678u64;
        let mut uniform = move || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            ((seed >> 11) as f64 / (1u64 << 53) as f64).max(1e-12)
        };
        let (main, sub, tii_power) = (5u8, 3usize, 10.0f32);
        let mut dec = TiiDecoder::new();
        let mut codes = None;
        for f in 0..SETTLE_FRAMES + 2 * dec.integration {
            let mut fft = vec![Complex32::new(0.0, 0.0); T_U];
            for k in [T_U - 768, T_U - 384, 1, 385] {
                for bin in k..k + 384 {
                    // unit noise power per carrier
                    let (r, ph) = ((-uniform().ln()).sqrt() as f32, (2.0 * std::f64::consts::PI * uniform()) as f32);
                    fft[bin] = Complex32::from_polar(r, ph);
                }
                for b in (0..8).filter(|b| f % 2 == 0 && tii_pattern(main) & (0x80 >> b) != 0) {
                    let i = sub + 24 * b;
                    let c = Complex32::from_polar(tii_power.sqrt(), (2.0 * std::f64::consts::PI * uniform()) as f32);
                    fft[k + 2 * i] += c;
                    fft[k + 2 * i + 1] += c;
                }
            }
            codes = dec.push(&fft).or(codes);
        }
        let codes = codes.expect("a result after the integration");
        let c = codes.iter().find(|c| c.main == main && c.sub as usize == sub).expect("the code found");
        // its carriers over the null symbol (noise plus the 32 TII carriers), on the data carrier scale
        let null_mean = 1.0 + 32.0 * tii_power / 1536.0;
        let want = 10.0 * (tii_power / null_mean).log10() - TII_CARRIER_DB;
        let got = c.snr_db.expect("own SNR");
        assert!((got - want).abs() < 0.7, "own SNR {got:.2} dB, want {want:.2} dB");
    }
}
