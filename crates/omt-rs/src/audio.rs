//! Audio layouts. OMT carries audio planar (every sample of channel 0, then
//! channel 1, ...); most APIs want it interleaved (frame by frame).
//!
//! Only the order is handled here. How a sample is converted (its scale, its
//! rounding) is the caller's, passed in as a function; pass `|s| s` to keep
//! the samples as they are.

/// Interleaves `planar`, which holds `samples_per_channel` samples of each
/// channel in turn. Samples missing from the end count as zero.
pub fn interleave<S: Copy + Default, D>(
    planar: &[S],
    channels: usize,
    samples_per_channel: usize,
    convert: impl Fn(S) -> D,
) -> Vec<D> {
    let mut out = Vec::with_capacity(samples_per_channel * channels);
    for i in 0..samples_per_channel {
        for c in 0..channels {
            let sample = planar.get(c * samples_per_channel + i);
            out.push(convert(sample.copied().unwrap_or_default()));
        }
    }
    out
}

/// Puts `interleaved` into OMT's planar order in `out`, replacing what it
/// held. An incomplete last frame is dropped.
pub fn planarize<S: Copy, D>(
    interleaved: &[S],
    channels: usize,
    convert: impl Fn(S) -> D,
    out: &mut Vec<D>,
) {
    let channels = channels.max(1);
    let samples_per_channel = interleaved.len() / channels;
    out.clear();
    out.reserve(samples_per_channel * channels);
    for c in 0..channels {
        out.extend((0..samples_per_channel).map(|i| convert(interleaved[i * channels + c])));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_layouts_round_trip_in_every_channel_count() {
        for channels in [1, 2, 3, 8, 32] {
            let planar: Vec<f32> = (0..channels * 5).map(|i| i as f32).collect();
            let interleaved = interleave(&planar, channels, 5, |s| s);
            // The first frame is each channel's first sample.
            let first: Vec<f32> = (0..channels).map(|c| (c * 5) as f32).collect();
            assert_eq!(interleaved[..channels], first);
            let mut back = vec![9.0; 3];
            planarize(&interleaved, channels, |s| s, &mut back);
            assert_eq!(back, planar);
        }
    }

    #[test]
    fn samples_are_converted_the_callers_way() {
        let truncated = interleave(&[0.5f32, -0.5], 2, 1, |s| (s * 32767.0) as i16);
        assert_eq!(truncated, [16383, -16383]);
        let mut planar = Vec::new();
        planarize(&[16384i16, -32768], 2, |s| s as f32 / 32768.0, &mut planar);
        assert_eq!(planar, [0.5, -1.0]);
    }

    #[test]
    fn a_short_buffer_is_padded_and_a_partial_frame_dropped() {
        assert_eq!(interleave(&[1, 2, 3], 2, 2, |s| s), [1, 3, 2, 0]);
        let mut planar = Vec::new();
        planarize(&[1, 2, 3, 4, 5], 2, |s| s, &mut planar);
        assert_eq!(planar, [1, 3, 2, 4]);
        planarize(&[1], 0, |s| s, &mut planar);
        assert_eq!(planar, [1]);
    }
}
