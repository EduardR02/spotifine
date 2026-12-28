//! Rational-ratio Kaiser-windowed sinc polyphase resampler.
//!
//! Tracks position as an exact rational (`phase / phase_count`, step `step`)
//! so output frame counts never drift. Dispatches to AVX2/NEON SIMD for stereo.

use std::f64::consts::PI;

/// Filter length (taps per output sample), giving < -109 dB reconstruction error.
const TAPS: usize = 64;

/// Taps before the reconstructed instant (`TAPS - CENTER` frames of look-ahead).
const CENTER: usize = TAPS / 2 - 1;

/// Kaiser beta parameter balancing stopband attenuation (-116 dB at 10 kHz)
/// against transition width (0.009 dB droop at 20 kHz).
const KAISER_BETA: f64 = 11.0;

/// Cap on precomputed phases (bounds coefficient table to ~1 MiB). Position
/// arithmetic stays exact rational even if a near-coprime rate hits this cap.
const MAX_PHASES: usize = 4096;

/// Streaming resampler for one fixed rate pair.
pub struct Resampler {
    bank: FilterBank,
    /// Phases actually stored: `min(phase_count, MAX_PHASES)`.
    table_phases: usize,
    /// Input frames advanced per output frame, as `step` over `phase_count`.
    step: usize,
    phase_count: usize,
    channels: usize,
    /// Interleaved input: `CENTER` frames of left context, then everything not
    /// yet consumed.
    history: Vec<f32>,
    /// Frame index into `history` that the next output sample sits on.
    cursor: usize,
    /// Fractional part of that position, over `phase_count`.
    phase: usize,
}

enum FilterBank {
    /// `table_phases * TAPS` coefficients, oldest tap first. Dispatches to
    /// stereo AVX2+FMA (x86_64) or NEON (aarch64) when `channels == 2`.
    Scalar(Vec<f32>),
    #[cfg(test)]
    /// Pure sequential scalar oracle for bit-exactness verification in tests.
    ScalarOracle(Vec<f32>),
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    Stereo48k(&'static stereo_48k::Bank),
}

impl Resampler {
    /// Builds a resampler for `input_rate` to `output_rate`, or `None` when the
    /// rates match and the samples should pass through untouched.
    pub fn new(input_rate: u32, output_rate: u32, channels: u16) -> Option<Resampler> {
        if input_rate == output_rate || input_rate == 0 || output_rate == 0 || channels == 0 {
            return None;
        }

        let divisor = gcd(input_rate as usize, output_rate as usize);
        let step = input_rate as usize / divisor;
        let phase_count = output_rate as usize / divisor;
        let table_phases = phase_count.min(MAX_PHASES);

        // Cutoff at the lower Nyquist limit, in cycles per input sample.
        let cutoff = 0.5 * f64::from(input_rate.min(output_rate)) / f64::from(input_rate);

        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        let bank = if (input_rate, output_rate, channels) == (44_100, 48_000, 2)
            && stereo_48k::is_available()
        {
            FilterBank::Stereo48k(&stereo_48k::BANK)
        } else {
            FilterBank::Scalar(build_bank(table_phases, cutoff))
        };
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        let bank = FilterBank::Scalar(build_bank(table_phases, cutoff));

        let mut resampler = Resampler {
            bank,
            table_phases,
            step,
            phase_count,
            channels: channels as usize,
            history: Vec::new(),
            cursor: 0,
            phase: 0,
        };
        resampler.reset();
        Some(resampler)
    }

    /// Discards filter state at a discontinuity and restarts phase at zero.
    pub fn reset(&mut self) {
        self.history.clear();
        self.history.resize(CENTER * self.channels, 0.0);
        self.cursor = CENTER;
        self.phase = 0;
    }

    fn output_capacity(&self, input_samples: usize) -> usize {
        input_samples * self.phase_count / self.step + self.channels
    }

    /// Consumes interleaved `input` and appends completed output frames to `out`.
    pub fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        out.reserve(self.output_capacity(input.len()));
        self.history.extend_from_slice(input);

        self.emit_available(out);

        // Everything before the current left context is spent.
        let spent = self.cursor - CENTER;
        self.history.drain(..spent * self.channels);
        self.cursor = CENTER;
    }

    fn emit_available(&mut self, out: &mut Vec<f32>) {
        let (phases, allow_stereo_simd) = match &self.bank {
            FilterBank::Scalar(phases) => (phases, true),
            #[cfg(test)]
            FilterBank::ScalarOracle(phases) => (phases, false),
            #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
            FilterBank::Stereo48k(bank) => {
                // SAFETY: new only selects this bank for AVX2/NEON stereo, step 147/160.
                unsafe { bank.emit(&self.history, &mut self.cursor, &mut self.phase, out) };
                return;
            }
        };
        if allow_stereo_simd && self.channels == 2 {
            #[cfg(target_arch = "x86_64")]
            if is_x86_feature_detected!("avx2") && is_x86_feature_detected!("fma") {
                // SAFETY: guarded by runtime AVX2 + FMA detection and `channels == 2`.
                unsafe {
                    emit_stereo_avx2_fma(
                        phases,
                        self.table_phases,
                        self.step,
                        self.phase_count,
                        &self.history,
                        &mut self.cursor,
                        &mut self.phase,
                        out,
                    );
                }
                return;
            }
            #[cfg(target_arch = "aarch64")]
            {
                // SAFETY: NEON is mandatory on aarch64 and `channels == 2`.
                unsafe {
                    emit_stereo_neon(
                        phases,
                        self.table_phases,
                        self.step,
                        self.phase_count,
                        &self.history,
                        &mut self.cursor,
                        &mut self.phase,
                        out,
                    );
                }
                return;
            }
        }
        let frames = self.history.len() / self.channels;
        while self.cursor + TAPS - CENTER <= frames {
            let base = (self.cursor - CENTER) * self.channels;
            let window = &self.history[base..base + TAPS * self.channels];
            let index = if self.table_phases == self.phase_count {
                self.phase
            } else {
                self.phase * self.table_phases / self.phase_count
            };
            let coefficients = &phases[index * TAPS..(index + 1) * TAPS];

            for channel in 0..self.channels {
                let mut sum = 0.0f32;
                for (tap, coefficient) in coefficients.iter().enumerate() {
                    sum += window[tap * self.channels + channel] * coefficient;
                }
                out.push(sum);
            }

            let advanced = self.phase + self.step;
            self.cursor += advanced / self.phase_count;
            self.phase = advanced % self.phase_count;
        }
    }

    /// Emit the remaining input frames using silence as EOF look-ahead.
    /// Reset afterwards so a later Play cannot emit the padding as old audio.
    pub fn finish(&mut self, out: &mut Vec<f32>) {
        let frames = self.history.len() / self.channels;
        let pending = frames.saturating_sub(self.cursor);
        if pending != 0 {
            // One fewer padded frame emits precisely the original remainder.
            self.history.resize(self.history.len() + (TAPS - CENTER - 1) * self.channels, 0.0);
            self.process(&[], out);
        }
        self.reset();
    }
}

fn gcd(mut left: usize, mut right: usize) -> usize {
    while right != 0 {
        (left, right) = (right, left % right);
    }
    left
}

/// Windowed-sinc coefficients per phase, each normalised to unity DC gain.
fn build_bank(table_phases: usize, cutoff: f64) -> Vec<f32> {
    let half_width = (TAPS / 2) as f64;
    let beta_scale = bessel_i0(KAISER_BETA);
    let mut bank = Vec::with_capacity(table_phases * TAPS);

    for phase in 0..table_phases {
        let fraction = phase as f64 / table_phases as f64;
        let start = bank.len();
        let mut sum = 0.0f64;

        for tap in 0..TAPS {
            let offset = CENTER as f64 - tap as f64 + fraction;
            let value = kernel(offset, half_width, cutoff, beta_scale);
            sum += value;
            bank.push(value as f32);
        }

        if sum.abs() > f64::EPSILON {
            for coefficient in &mut bank[start..] {
                *coefficient = (f64::from(*coefficient) / sum) as f32;
            }
        }
    }

    bank
}

fn kernel(offset: f64, half_width: f64, cutoff: f64, beta_scale: f64) -> f64 {
    let ratio = offset / half_width;
    if ratio.abs() >= 1.0 {
        return 0.0;
    }
    let window = bessel_i0(KAISER_BETA * (1.0 - ratio * ratio).sqrt()) / beta_scale;
    let x = 2.0 * cutoff * offset;
    let sinc = if x.abs() < 1e-12 {
        1.0
    } else {
        (PI * x).sin() / (PI * x)
    };
    2.0 * cutoff * sinc * window
}

/// Modified Bessel function I0(x) via power series (converges rapidly for x <= KAISER_BETA).
fn bessel_i0(x: f64) -> f64 {
    let quarter_square = x * x / 4.0;
    let mut term = 1.0f64;
    let mut sum = 1.0f64;
    for k in 1..64 {
        term *= quarter_square / (k as f64 * k as f64);
        sum += term;
        if term < sum * 1e-17 {
            break;
        }
    }
    sum
}

/// General stereo polyphase FIR kernel for arbitrary rate ratios on x86_64
/// (96/192 kHz DACs, downsampling, etc.): processes 8 taps (16 stereo floats)
/// per loop step with two independent AVX2+FMA accumulators.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
#[allow(clippy::too_many_arguments)]
unsafe fn emit_stereo_avx2_fma(
    phases: &[f32],
    table_phases: usize,
    step: usize,
    phase_count: usize,
    history: &[f32],
    cursor: &mut usize,
    phase: &mut usize,
    out: &mut Vec<f32>,
) {
    use std::arch::x86_64::*;

    const _: () = assert!(TAPS % 8 == 0);
    let frames = history.len() / 2;
    while *cursor + TAPS - CENTER <= frames {
        let base = (*cursor - CENTER) * 2;
        let index = if table_phases == phase_count {
            *phase
        } else {
            *phase * table_phases / phase_count
        };
        let coeff_ptr = unsafe { phases.as_ptr().add(index * TAPS) };
        let win_ptr = unsafe { history.as_ptr().add(base) };

        let mut acc0 = _mm256_setzero_ps();
        let mut acc1 = _mm256_setzero_ps();
        let mut tap = 0usize;
        while tap < TAPS {
            // SAFETY: `index * TAPS + tap + 8 <= phases.len()` and
            // `base + (tap + 8) * 2 <= history.len()`.
            unsafe {
                let c0 = _mm_loadu_ps(coeff_ptr.add(tap));
                let c0_lo = _mm_unpacklo_ps(c0, c0);
                let c0_hi = _mm_unpackhi_ps(c0, c0);
                let c0_dup = _mm256_insertf128_ps::<1>(_mm256_castps128_ps256(c0_lo), c0_hi);
                let x0 = _mm256_loadu_ps(win_ptr.add(tap * 2));
                acc0 = _mm256_fmadd_ps(x0, c0_dup, acc0);

                let c1 = _mm_loadu_ps(coeff_ptr.add(tap + 4));
                let c1_lo = _mm_unpacklo_ps(c1, c1);
                let c1_hi = _mm_unpackhi_ps(c1, c1);
                let c1_dup = _mm256_insertf128_ps::<1>(_mm256_castps128_ps256(c1_lo), c1_hi);
                let x1 = _mm256_loadu_ps(win_ptr.add((tap + 4) * 2));
                acc1 = _mm256_fmadd_ps(x1, c1_dup, acc1);
            }
            tap += 8;
        }
        let acc = _mm256_add_ps(acc0, acc1);
        let sum4 = _mm_add_ps(_mm256_castps256_ps128(acc), _mm256_extractf128_ps::<1>(acc));
        let sum2 = _mm_add_ps(sum4, _mm_movehl_ps(sum4, sum4));
        let mut pair = [0.0f32; 4];
        unsafe { _mm_storeu_ps(pair.as_mut_ptr(), sum2) };
        out.push(pair[0]);
        out.push(pair[1]);

        let advanced = *phase + step;
        *cursor += advanced / phase_count;
        *phase = advanced % phase_count;
    }
}

/// General stereo polyphase FIR kernel for arbitrary rate ratios on aarch64
/// (Apple Silicon 96/192 kHz, downsampling, etc.): processes 4 taps (8 stereo
/// floats) per loop step with two independent NEON FMA accumulators.
#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
#[allow(clippy::too_many_arguments)]
unsafe fn emit_stereo_neon(
    phases: &[f32],
    table_phases: usize,
    step: usize,
    phase_count: usize,
    history: &[f32],
    cursor: &mut usize,
    phase: &mut usize,
    out: &mut Vec<f32>,
) {
    use std::arch::aarch64::*;

    const _: () = assert!(TAPS % 4 == 0);
    let frames = history.len() / 2;
    while *cursor + TAPS - CENTER <= frames {
        let base = (*cursor - CENTER) * 2;
        let index = if table_phases == phase_count {
            *phase
        } else {
            *phase * table_phases / phase_count
        };
        let coeff_ptr = unsafe { phases.as_ptr().add(index * TAPS) };
        let win_ptr = unsafe { history.as_ptr().add(base) };

        let mut acc0 = vdupq_n_f32(0.0);
        let mut acc1 = vdupq_n_f32(0.0);
        let mut tap = 0usize;
        while tap < TAPS {
            unsafe {
                let c4 = vld1q_f32(coeff_ptr.add(tap));
                let c_lo = vzip1q_f32(c4, c4);
                let c_hi = vzip2q_f32(c4, c4);
                let x_lo = vld1q_f32(win_ptr.add(tap * 2));
                let x_hi = vld1q_f32(win_ptr.add(tap * 2 + 4));
                acc0 = vfmaq_f32(acc0, x_lo, c_lo);
                acc1 = vfmaq_f32(acc1, x_hi, c_hi);
            }
            tap += 4;
        }
        let sum4 = vaddq_f32(acc0, acc1);
        let sum2 = vadd_f32(vget_low_f32(sum4), vget_high_f32(sum4));
        out.push(vget_lane_f32::<0>(sum2));
        out.push(vget_lane_f32::<1>(sum2));

        let advanced = *phase + step;
        *cursor += advanced / phase_count;
        *phase = advanced % phase_count;
    }
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
mod stereo_48k {
    use std::sync::LazyLock;

    use super::{CENTER, TAPS};

    const STEP: usize = 147;
    const PHASES: usize = 160;
    const BATCH: usize = 16;

    #[cfg(target_arch = "x86_64")]
    const GROUPS: usize = 4;
    #[cfg(target_arch = "aarch64")]
    const GROUPS: usize = 8;

    const FRAMES_PER_GROUP: usize = BATCH / GROUPS;
    const LANES: usize = FRAMES_PER_GROUP * 2;

    pub(super) fn is_available() -> bool {
        #[cfg(target_arch = "x86_64")]
        {
            is_x86_feature_detected!("avx2")
        }
        #[cfg(target_arch = "aarch64")]
        {
            true
        }
    }

    pub(super) struct Bank {
        pub(super) phases: Vec<f32>,
        tiles: Box<[Tile]>,
    }

    pub(super) static BANK: LazyLock<Bank> = LazyLock::new(|| {
        let phases = super::build_bank(PHASES, 0.5);
        // Only ten starting phases need tiles (~82 KiB shared across streams).
        let tiles = (0..PHASES)
            .step_by(BATCH)
            .map(|p| Tile::new(p, &phases))
            .collect();
        Bank { phases, tiles }
    });

    // Each SIMD vector covers `FRAMES_PER_GROUP` consecutive stereo outputs.
    // Lagging lanes shift coefficients by one tap so loads stay contiguous.
    #[cfg_attr(target_arch = "x86_64", repr(C, align(32)))]
    #[cfg_attr(target_arch = "aarch64", repr(C, align(16)))]
    struct Tile {
        coeff: [[[f32; LANES]; GROUPS]; TAPS + 1],
        offset: [usize; GROUPS],
        lag_mask: [[u32; LANES]; GROUPS],
    }

    impl Tile {
        fn new(phase: usize, phases: &[f32]) -> Self {
            let mut tile = Self {
                coeff: [[[0.0; LANES]; GROUPS]; TAPS + 1],
                offset: [0; GROUPS],
                lag_mask: [[0; LANES]; GROUPS],
            };
            for group in 0..GROUPS {
                let start = phase + group * FRAMES_PER_GROUP * STEP;
                let base = start / PHASES;
                tile.offset[group] = base * 2;
                for frame in 0..FRAMES_PER_GROUP {
                    let position = start + frame * STEP;
                    let lag = base + frame - position / PHASES;
                    debug_assert!(lag <= 1);
                    let lanes = frame * 2..frame * 2 + 2;
                    tile.lag_mask[group][lanes.clone()].fill(if lag == 1 { u32::MAX } else { 0 });
                    let index = position % PHASES * TAPS;
                    for (tap, &coefficient) in phases[index..index + TAPS].iter().enumerate() {
                        tile.coeff[tap + 1 - lag][group][lanes.clone()].fill(coefficient);
                    }
                }
            }
            tile
        }
    }

    impl Bank {
        #[cfg_attr(target_arch = "x86_64", target_feature(enable = "avx2"))]
        #[cfg_attr(target_arch = "aarch64", target_feature(enable = "neon"))]
        pub(super) unsafe fn emit(
            &self,
            history: &[f32],
            cursor: &mut usize,
            phase: &mut usize,
            out: &mut Vec<f32>,
        ) {
            let frames = history.len() / 2;
            while *cursor + TAPS - CENTER <= frames {
                let base = *cursor - CENTER;
                let advance = if *phase % BATCH == 0 && frames - base >= TAPS + BATCH - 1 {
                    let tile = &self.tiles[*phase / BATCH];
                    out.reserve(BATCH * 2);
                    // SAFETY: `frames - base >= TAPS + BATCH - 1` bounds every
                    // group's load at tap `TAPS - 1` within `history`, and
                    // `reserve` guarantees room for `BATCH * 2` output floats.
                    unsafe {
                        tile.write(
                            history.as_ptr().add(base * 2),
                            out.as_mut_ptr().add(out.len()),
                        );
                        out.set_len(out.len() + BATCH * 2);
                    }
                    STEP * BATCH
                } else {
                    let window = &history[base * 2..(base + TAPS) * 2];
                    let index = *phase * TAPS;
                    let mut pair = [0.0; 2];
                    for (sample, &c) in
                        window.chunks_exact(2).zip(&self.phases[index..index + TAPS])
                    {
                        pair[0] += sample[0] * c;
                        pair[1] += sample[1] * c;
                    }
                    out.extend_from_slice(&pair);
                    STEP
                };
                let advanced = *phase + advance;
                *cursor += advanced / PHASES;
                *phase = advanced % PHASES;
            }
        }
    }

    impl Tile {
        #[cfg(target_arch = "x86_64")]
        #[target_feature(enable = "avx2")]
        unsafe fn write(&self, src: *const f32, dst: *mut f32) {
            use std::arch::x86_64::*;

            let mut sum = [_mm256_setzero_ps(); GROUPS];
            let mut lag = [_mm256_setzero_ps(); GROUPS];
            let previous = _mm256_setr_epi32(0, 1, 0, 1, 2, 3, 4, 5);
            // SAFETY: emit checked the input and output spans. Each coefficient
            // vector is 32-byte aligned; sample loads/stores may be unaligned.
            unsafe {
                for group in 0..GROUPS {
                    lag[group] =
                        _mm256_castsi256_ps(_mm256_loadu_si256(self.lag_mask[group].as_ptr().cast()));
                    let x = _mm256_permutevar8x32_ps(
                        _mm256_loadu_ps(src.add(self.offset[group])),
                        previous,
                    );
                    let c = _mm256_load_ps(self.coeff[0][group].as_ptr());
                    sum[group] =
                        _mm256_and_ps(lag[group], _mm256_add_ps(sum[group], _mm256_mul_ps(x, c)));
                }
                for tap in 0..TAPS - 1 {
                    for (group, acc) in sum.iter_mut().enumerate() {
                        let x = _mm256_loadu_ps(src.add(self.offset[group] + tap * 2));
                        let c = _mm256_load_ps(self.coeff[tap + 1][group].as_ptr());
                        *acc = _mm256_add_ps(*acc, _mm256_mul_ps(x, c));
                    }
                }
                for group in 0..GROUPS {
                    let x = _mm256_loadu_ps(src.add(self.offset[group] + (TAPS - 1) * 2));
                    let c = _mm256_load_ps(self.coeff[TAPS][group].as_ptr());
                    let last = _mm256_add_ps(sum[group], _mm256_mul_ps(x, c));
                    _mm256_storeu_ps(
                        dst.add(group * LANES),
                        _mm256_blendv_ps(last, sum[group], lag[group]),
                    );
                }
            }
        }

        #[cfg(target_arch = "aarch64")]
        #[target_feature(enable = "neon")]
        unsafe fn write(&self, src: *const f32, dst: *mut f32) {
            use std::arch::aarch64::*;

            let zero = vdupq_n_f32(0.0);
            let mut sum = [zero; GROUPS];
            let mut lag = [vdupq_n_u32(0); GROUPS];
            unsafe {
                for group in 0..GROUPS {
                    lag[group] = vld1q_u32(self.lag_mask[group].as_ptr());
                    let first = vld1_f32(src.add(self.offset[group]));
                    let x = vcombine_f32(first, first);
                    let c = vld1q_f32(self.coeff[0][group].as_ptr());
                    sum[group] = vbslq_f32(lag[group], vmulq_f32(x, c), zero);
                }
                for tap in 0..TAPS - 1 {
                    for (group, acc) in sum.iter_mut().enumerate() {
                        let x = vld1q_f32(src.add(self.offset[group] + tap * 2));
                        let c = vld1q_f32(self.coeff[tap + 1][group].as_ptr());
                        *acc = vaddq_f32(*acc, vmulq_f32(x, c));
                    }
                }
                for group in 0..GROUPS {
                    let x = vld1q_f32(src.add(self.offset[group] + (TAPS - 1) * 2));
                    let c = vld1q_f32(self.coeff[TAPS][group].as_ptr());
                    let last = vaddq_f32(sum[group], vmulq_f32(x, c));
                    vst1q_f32(dst.add(group * LANES), vbslq_f32(lag[group], sum[group], last));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const IN_RATE: u32 = 44_100;
    const OUT_RATE: u32 = 48_000;
    const CHANNELS: u16 = 2;

    /// Keep the original, general convolution as a separately selected oracle.
    fn scalar_48k() -> Resampler {
        let mut r = Resampler::new(IN_RATE, OUT_RATE, CHANNELS).unwrap();
        r.bank = FilterBank::ScalarOracle(build_bank(160, 0.5));
        r
    }

    fn stereo_noise(frames: usize) -> Vec<f32> {
        let mut seed = 527_946_763u32;
        (0..frames * 2).map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            (seed as i32 as f32) / i32::MAX as f32
        }).collect()
    }

    fn assert_bits(actual: &[f32], expected: &[f32]) {
        assert_eq!(actual.len(), expected.len());
        for (n, (a, b)) in actual.iter().zip(expected).enumerate() {
            assert_eq!(a.to_bits(), b.to_bits(), "different bits at sample {n}: {a} != {b}");
        }
    }

    fn assert_state(actual: &Resampler, expected: &Resampler) {
        assert_eq!((actual.cursor, actual.phase), (expected.cursor, expected.phase));
        assert_bits(&actual.history, &expected.history);
    }

    fn compare_stream(
        actual: &mut Resampler, scalar: &mut Resampler, input: &[f32], packets: &[usize], eof: bool,
    ) {
        // Nonempty destinations exercise append semantics, including the SIMD stores.
        let (mut output, mut reference) = (vec![19.75], vec![19.75]);
        let mut frame = 0;
        for &packet in packets.iter().cycle() {
            let next = (frame + packet).min(input.len() / 2);
            let samples = &input[frame * 2..next * 2];
            let before = output.len();
            actual.process(samples, &mut output);
            scalar.process(samples, &mut reference);
            // floor(p * 147 / 160) + 32 must be strictly less than the input
            // received. Check that deadline after *each* call, not just at EOF.
            let ready = next.saturating_sub(32);
            assert_eq!(output.len(), 1 + 2 * (ready * 160).div_ceil(147), "at input frame {next}");
            assert_bits(&output[before..], &reference[before..]);
            assert_state(actual, scalar);
            frame = next;
            if frame == input.len() / 2 {
                break;
            }
        }
        if eof {
            for _ in 0..2 {
                let before = output.len();
                actual.finish(&mut output);
                scalar.finish(&mut reference);
                assert_eq!(output.len(), 1 + 2 * (frame * 160).div_ceil(147));
                assert_bits(&output[before..], &reference[before..]);
                assert_state(actual, scalar);
            }
        } else {
            actual.reset(); // seek with nonzero phase and live history
            scalar.reset();
            assert_state(actual, scalar);
        }
        assert_eq!(output[0], 19.75);
    }

    #[test]
    fn stereo_dispatch_preserves_bits_and_every_frame_deadline() {
        let mut actual = Resampler::new(IN_RATE, OUT_RATE, CHANNELS).unwrap();
        #[cfg(target_arch = "x86_64")]
        assert_eq!(matches!(actual.bank, FilterBank::Stereo48k(_)), is_x86_feature_detected!("avx2"));
        #[cfg(target_arch = "aarch64")]
        assert!(matches!(actual.bank, FilterBank::Stereo48k(_)));
        let mut scalar = scalar_48k();
        let noise = stereo_noise(4_097);
        let mut impulses = vec![0.0; noise.len()];
        for boundary in [1, 16, 32, 33, 47, 64, 147, 160, 1024, 4096] {
            for n in [boundary - 1, boundary] {
                impulses[n * 2 + n % 2] = if n % 2 == 0 { 1.0 } else { -0.5 };
            }
        }
        for schedule in [&[1][..], &[0, 1, 31, 0, 2, 15, 16, 17, 160, 409], &[1024], &[4097]] {
            compare_stream(&mut actual, &mut scalar, &noise, schedule, false);
            compare_stream(&mut actual, &mut scalar, &impulses, schedule, true);
            compare_stream(&mut actual, &mut scalar, &noise, schedule, true);
        }
        for frames in [0, 1, 31, 32, 33, 34, 46, 47, 48, 49, 64, 147, 160] {
            compare_stream(&mut actual, &mut scalar, &noise[..frames * 2], &[0, 17], true);
        }
    }

    #[test]
    fn rate_dispatch_and_common_device_rates() {
        assert!(Resampler::new(IN_RATE, IN_RATE, CHANNELS).is_none());
        for (input, output, channels) in [
            (44_100, 48_000, 1),
            (44_100, 48_000, 6),
            (48_000, 44_100, 2),
            (44_100, 96_000, 2),
            (88_200, 96_000, 2),
        ] {
            assert!(matches!(
                Resampler::new(input, output, channels).unwrap().bank,
                FilterBank::Scalar(_)
            ));
        }

        let input = tone(1_000.0, 1);
        for rate in [48_000u32, 88_200, 96_000, 192_000, 32_000, 22_050] {
            let mut resampler = Resampler::new(IN_RATE, rate, CHANNELS).unwrap();
            let mut out = Vec::new();
            resampler.process(&input, &mut out);
            let frames = (out.len() / CHANNELS as usize) as f64;
            let expected = f64::from(rate);
            let lookahead = TAPS as f64 * expected / f64::from(IN_RATE);
            assert!(
                frames <= expected && expected - frames <= lookahead,
                "{rate} Hz produced {frames} frames, expected {expected} - <={lookahead:.0}"
            );
        }
    }

    #[test]
    fn eof_flush_emits_every_remaining_frame_once_and_resets_history() {
        for (input_rate, output_rate) in [(44_100, 48_000), (48_000, 44_100), (44_100, 96_000)] {
            for frames in [1, 17, 33, 137, 4_410] {
                let mut resampler = Resampler::new(input_rate, output_rate, CHANNELS).unwrap();
                let mut output = Vec::new();
                resampler.process(&vec![0.25; frames * CHANNELS as usize], &mut output);
                resampler.finish(&mut output);
                let expected = (frames * output_rate as usize).div_ceil(input_rate as usize);
                assert_eq!(output.len(), expected * CHANNELS as usize);
                let flushed = output.len();
                resampler.finish(&mut output);
                assert_eq!(output.len(), flushed, "EOF must not emit padding twice");
                let mut silence = Vec::new();
                resampler.process(&vec![0.0; 100 * CHANNELS as usize], &mut silence);
                resampler.finish(&mut silence);
                assert!(silence.iter().all(|sample| *sample == 0.0), "old audio must not bleed into Play");
            }
        }
    }

    fn resample_all(resampler: &mut Resampler, input: &[f32], chunk: usize) -> Vec<f32> {
        let mut out = Vec::new();
        for piece in input.chunks(chunk) {
            resampler.process(piece, &mut out);
        }
        out
    }

    fn error_db(resampled: &[f32], freq: f64) -> f64 {
        let frames = resampled.len() / CHANNELS as usize;
        let skip = OUT_RATE as usize / 10;
        let (mut signal, mut noise) = (0.0f64, 0.0f64);
        for p in skip..frames - skip {
            let want = (std::f64::consts::TAU * freq * p as f64 / f64::from(OUT_RATE)).sin();
            let got = f64::from(resampled[p * CHANNELS as usize]);
            signal += want * want;
            noise += (got - want) * (got - want);
        }
        10.0 * (noise / signal).log10()
    }

    fn tone(freq: f64, seconds: usize) -> Vec<f32> {
        let frames = IN_RATE as usize * seconds;
        let mut out = Vec::with_capacity(frames * CHANNELS as usize);
        for n in 0..frames {
            let s = (std::f64::consts::TAU * freq * n as f64 / f64::from(IN_RATE)).sin() as f32;
            out.push(s);
            out.push(s);
        }
        out
    }

    #[test]
    fn frequency_response_unity_gain_and_passband_flatness() {
        let resampler = Resampler::new(IN_RATE, OUT_RATE, CHANNELS).unwrap();
        let phases = match &resampler.bank {
            FilterBank::Scalar(phases) | FilterBank::ScalarOracle(phases) => phases,
            #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
            FilterBank::Stereo48k(bank) => &bank.phases,
        };
        for phase in 0..resampler.table_phases {
            let sum: f32 = phases[phase * TAPS..(phase + 1) * TAPS].iter().sum();
            assert!((sum - 1.0).abs() < 1e-5, "phase {phase} sums to {sum}");
        }

        for freq in [100.0, 1_000.0, 5_000.0, 10_000.0, 15_000.0, 19_000.0] {
            let mut r = Resampler::new(IN_RATE, OUT_RATE, CHANNELS).unwrap();
            let out = resample_all(&mut r, &tone(freq, 2), 1024);
            let db = error_db(&out, freq);
            assert!(db < -105.0, "reconstruction error at {freq} Hz was {db:.1} dB");
        }

        let mut r = Resampler::new(IN_RATE, OUT_RATE, CHANNELS).unwrap();
        let out = resample_all(&mut r, &tone(20_000.0, 2), 1024);
        let error = 10f64.powf(error_db(&out, 20_000.0) / 20.0);
        let droop_db = -20.0 * (1.0 - error).log10();
        assert!(droop_db < 0.05, "20 kHz droop was {droop_db:.3} dB");
    }

    #[test]
    fn output_frame_count_is_exact_and_chunk_independent() {
        let input = tone(1_000.0, 10);
        let frames_in = input.len() / CHANNELS as usize;
        let ideal = frames_in as u64 * u64::from(OUT_RATE) / u64::from(IN_RATE);

        for chunk in [256usize, 1152, 4096, 32_768] {
            let mut resampler = Resampler::new(IN_RATE, OUT_RATE, CHANNELS).unwrap();
            let out = resample_all(&mut resampler, &input, chunk * CHANNELS as usize);
            let frames_out = (out.len() / CHANNELS as usize) as u64;
            let shortfall = ideal.saturating_sub(frames_out);
            assert!(
                shortfall <= TAPS as u64 && frames_out <= ideal,
                "chunk {chunk}: produced {frames_out} frames, ideal {ideal}"
            );
        }
    }

    #[test]
    fn channels_do_not_bleed_into_each_other() {
        let frames = IN_RATE as usize;
        let mut input = Vec::with_capacity(frames * 2);
        for n in 0..frames {
            input.push((std::f64::consts::TAU * 1_000.0 * n as f64 / 44_100.0).sin() as f32);
            input.push(0.0);
        }
        let mut resampler = Resampler::new(IN_RATE, OUT_RATE, CHANNELS).unwrap();
        let out = resample_all(&mut resampler, &input, 1024);

        let right_peak = out
            .iter()
            .skip(1)
            .step_by(2)
            .fold(0.0f32, |peak, s| peak.max(s.abs()));
        assert!(right_peak < 1e-4, "silent channel picked up {right_peak}");
    }

    #[test]
    fn general_stereo_simd_matches_scalar_oracle_across_rates() {
        let noise = stereo_noise(1_024);
        for (input_rate, output_rate) in [
            (44_100u32, 96_000u32),
            (44_100, 192_000),
            (48_000, 44_100),
            (88_200, 96_000),
        ] {
            let mut simd = Resampler::new(input_rate, output_rate, CHANNELS).unwrap();
            let mut oracle = Resampler::new(input_rate, output_rate, CHANNELS).unwrap();
            let FilterBank::Scalar(phases) = &oracle.bank else {
                panic!("expected general filter bank");
            };
            oracle.bank = FilterBank::ScalarOracle(phases.clone());

            let (mut got, mut want) = (Vec::new(), Vec::new());
            for chunk in noise.chunks(257 * 2) {
                simd.process(chunk, &mut got);
                oracle.process(chunk, &mut want);
            }
            simd.finish(&mut got);
            oracle.finish(&mut want);

            assert_eq!(got.len(), want.len());
            let max_diff = got
                .iter()
                .zip(want.iter())
                .map(|(a, b)| (a - b).abs())
                .fold(0.0f32, f32::max);
            assert!(
                max_diff < 1e-6,
                "{input_rate}->{output_rate}: max SIMD/scalar diff {max_diff} exceeded 1e-6"
            );
        }
    }
}
