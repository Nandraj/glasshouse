//! Portable audio conversion: any interleaved f32 mix format -> 16-bit stereo PCM
//! at the rate negotiated with the RDP client (linear resampling, stateful across packets).

pub struct Converter {
    in_ch: usize,
    /// Input frames consumed per output frame.
    ratio: f64,
    /// Read position in "virtual" frame coordinates: -1 is the last frame of the
    /// previous packet, 0 is the first frame of the current one.
    pos: f64,
    prev: [f32; 2],
}

impl Converter {
    pub fn new(in_ch: usize, in_rate: u32, out_rate: u32) -> Self {
        Self { in_ch: in_ch.max(1), ratio: in_rate as f64 / out_rate as f64, pos: 0.0, prev: [f32::NAN; 2] }
    }

    fn frame(&self, input: &[f32], i: usize) -> [f32; 2] {
        let o = i * self.in_ch;
        let l = input[o];
        let r = if self.in_ch > 1 { input[o + 1] } else { l };
        [l, r]
    }

    /// Convert one packet of interleaved samples. Output: little-endian i16 stereo bytes.
    pub fn process(&mut self, input: &[f32]) -> Vec<u8> {
        let frames = input.len() / self.in_ch;
        let mut out = Vec::with_capacity(((frames as f64 / self.ratio) as usize + 2) * 4);
        if frames == 0 {
            return out;
        }
        if self.prev[0].is_nan() {
            self.prev = self.frame(input, 0);
            self.pos = -1.0;
        }
        let last = (frames - 1) as f64;
        while self.pos < last {
            let i0 = self.pos.floor();
            let t = (self.pos - i0) as f32;
            let at = |k: isize| if k < 0 { self.prev } else { self.frame(input, k as usize) };
            let (a, b) = (at(i0 as isize), at(i0 as isize + 1));
            for c in 0..2 {
                let v = (a[c] + (b[c] - a[c]) * t).clamp(-1.0, 1.0);
                out.extend_from_slice(&((v * 32767.0) as i16).to_le_bytes());
            }
            self.pos += self.ratio;
        }
        self.prev = self.frame(input, frames - 1);
        self.pos -= frames as f64;
        out
    }
}

pub fn i16_to_f32(input: &[u8]) -> Vec<f32> {
    input.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0).collect()
}

pub fn f32_from_bytes(input: &[u8]) -> Vec<f32> {
    input.chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn samples(out: &[u8]) -> Vec<i16> {
        out.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect()
    }

    #[test]
    fn same_rate_passthrough_stereo() {
        let mut c = Converter::new(2, 44100, 44100);
        let input: Vec<f32> = (0..200).map(|i| (i as f32 / 200.0) - 0.5).collect();
        let out = samples(&c.process(&input));
        // Output frames ~= input frames (last frame is held for interpolation).
        assert!((out.len() / 2).abs_diff(100) <= 1, "{}", out.len() / 2);
        assert_eq!(out[0], ((input[0]) * 32767.0) as i16);
    }

    #[test]
    fn downsample_48k_to_44_1k_length_and_continuity() {
        let mut c = Converter::new(2, 48000, 44100);
        let mut total = 0usize;
        let mut last = 0f32;
        // 1 second in 10ms packets, 440 Hz sine
        for p in 0..100 {
            let mut input = Vec::new();
            for i in 0..480 {
                let n = p * 480 + i;
                let v = (n as f32 * 440.0 * std::f32::consts::TAU / 48000.0).sin() * 0.5;
                input.extend_from_slice(&[v, v]);
            }
            let out = samples(&c.process(&input));
            total += out.len() / 2;
            if let Some(&f) = out.first() {
                // no discontinuity at packet boundaries (sine step is small)
                assert!((f as f32 / 32767.0 - last).abs() < 0.2, "packet {p}");
            }
            last = *out.get(out.len().wrapping_sub(2)).unwrap_or(&0) as f32 / 32767.0;
        }
        assert!(total.abs_diff(44100) <= 2, "{total}");
    }

    #[test]
    fn mono_is_duplicated_and_clamped() {
        let mut c = Converter::new(1, 8000, 8000);
        let out = samples(&c.process(&[2.0, -2.0, 0.0]));
        assert_eq!(&out[..2], &[32767, 32767]);
    }
}
