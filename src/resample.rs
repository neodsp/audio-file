use audioadapter_buffers::direct::InterleavedSlice;
use num_traits::Float;
use rubato::Fft;
use rubato::Resampler as _;
use thiserror::Error;

#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ResampleError {
    #[error("could not create resampler")]
    Construction(#[from] rubato::ResamplerConstructionError),
    #[error("could not resample audio")]
    Process(#[from] rubato::ResampleError),
    #[error("channel count must not be zero")]
    ZeroChannels,
}

/// Resample interleaved audio from `sr_in` to `sr_out`, on up to `threads`
/// threads.
///
/// `audio_interleaved` must be frame aligned, which the reader guarantees.
pub(crate) fn resample<F: Float + rubato::Sample + Send>(
    audio_interleaved: &[F],
    num_channels: usize,
    sr_in: u32,
    sr_out: u32,
    threads: usize,
) -> Result<Vec<F>, ResampleError> {
    if num_channels == 0 {
        return Err(ResampleError::ZeroChannels);
    }
    if audio_interleaved.is_empty() {
        return Ok(Vec::new());
    }
    if threads > 1
        && let Some(out) = resample_split(
            audio_interleaved,
            num_channels,
            sr_in,
            sr_out,
            threads,
            MIN_RANGE_FRAMES,
        )?
    {
        return Ok(out);
    }
    resample_all(audio_interleaved, num_channels, sr_in, sr_out)
}

/// The shortest stretch of input a split resample gives a thread. Each range
/// costs a resampler of its own and one unit (a few hundred frames) of
/// warm-up, which this keeps negligible.
const MIN_RANGE_FRAMES: usize = 1 << 16;

/// The resampler every path builds, so that all of them filter alike.
fn resampler<F: Float + rubato::Sample>(
    num_channels: usize,
    sr_in: u32,
    sr_out: u32,
) -> Result<Fft<F>, ResampleError> {
    Ok(Fft::new(
        sr_in as usize,
        sr_out as usize,
        1024,
        num_channels,
        rubato::FixedSync::Both,
    )?)
}

/// [`resample_all`] cut into ranges of time that are resampled side by side,
/// with the same result, sample for sample; `None` when the input is too short
/// to split.
///
/// Rubato's FFT resampler works in units: `fft_size_in` input frames become
/// `fft_size_out` output frames, by a convolution whose tail is added onto the
/// next unit's output. A unit's output therefore depends on that unit's input
/// and the one before it, and nothing earlier. So a range of units is computed
/// exactly by a fresh resampler that starts one unit early and drops that
/// unit's output, which lacks the tail of the unit before it. The ranges
/// together form the same unit stream one resampler produces from the start,
/// and the output is that stream with the startup delay trimmed off, as long
/// as `process_all_into_buffer` makes it: input past the end is read as
/// silence either way.
fn resample_split<F: Float + rubato::Sample + Send>(
    audio_interleaved: &[F],
    num_channels: usize,
    sr_in: u32,
    sr_out: u32,
    threads: usize,
    min_frames: usize,
) -> Result<Option<Vec<F>>, ResampleError> {
    let frames = audio_interleaved.len() / num_channels;
    let probe = resampler::<F>(num_channels, sr_in, sr_out)?;
    let unit_out = probe.fft_size_out();
    let delay = probe.output_delay();
    // The output length `process_all_into_buffer` settles on.
    let expected = (probe.resample_ratio() * frames as f64).ceil() as usize;
    let units = (delay + expected).div_ceil(unit_out);
    let ranges = threads.min(frames / min_frames.max(1)).min(units);
    if ranges < 2 || delay >= unit_out {
        return Ok(None);
    }
    let bounds: Vec<usize> = (0..=ranges).map(|r| units * r / ranges).collect();

    let mut out = vec![F::zero(); expected * num_channels];
    let results: Vec<Result<(), ResampleError>> = std::thread::scope(|scope| {
        let mut rest = out.as_mut_slice();
        let mut handles = Vec::with_capacity(ranges);
        for units in bounds.windows(2) {
            let (first, end) = (units[0], units[1]);
            // Output frame `g` is frame `g + delay` of the unit stream.
            let from = (first * unit_out).saturating_sub(delay).min(expected);
            let to = (end * unit_out).saturating_sub(delay).min(expected);
            let (slice, tail) = std::mem::take(&mut rest).split_at_mut((to - from) * num_channels);
            rest = tail;
            handles.push(scope.spawn(move || {
                if slice.is_empty() {
                    return Ok(());
                }
                let stream =
                    unit_stream(audio_interleaved, num_channels, sr_in, sr_out, first..end)?;
                // The stream starts at unit `first`, i.e. at output frame
                // `first * unit_out - delay`, which is `from` past the first
                // range.
                let skip = from + delay - first * unit_out;
                slice.copy_from_slice(&stream[skip * num_channels..][..slice.len()]);
                Ok(())
            }));
        }
        handles
            .into_iter()
            .map(|handle| {
                handle
                    .join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
            })
            .collect()
    });
    results.into_iter().collect::<Result<(), _>>()?;
    Ok(Some(out))
}

/// The resampler's output for units `units` of the input, before any delay is
/// trimmed: `units.len() * fft_size_out` frames, interleaved.
fn unit_stream<F: Float + rubato::Sample>(
    audio_interleaved: &[F],
    num_channels: usize,
    sr_in: u32,
    sr_out: u32,
    units: std::ops::Range<usize>,
) -> Result<Vec<F>, ResampleError> {
    let mut resampler = resampler::<F>(num_channels, sr_in, sr_out)?;
    let (unit_in, unit_out) = (resampler.fft_size_in(), resampler.fft_size_out());
    // One unit of warm-up, whose output is dropped, when there is a unit before.
    let warm_up = units.start.min(1);
    let wanted = (units.len() + warm_up) * unit_out;

    let frames = audio_interleaved.len() / num_channels;
    let input = InterleavedSlice::new(audio_interleaved, num_channels, frames)
        .expect("Should be the right size");
    // Whole chunks are processed, so leave room for one past what is wanted.
    let capacity = wanted + resampler.output_frames_max();
    let mut stream = vec![F::zero(); capacity * num_channels];
    let mut output = InterleavedSlice::new_mut(&mut stream, num_channels, capacity)
        .expect("should be the right size");

    let mut indexing = rubato::Indexing {
        input_offset: ((units.start - warm_up) * unit_in).min(frames),
        output_offset: 0,
        active_channels_mask: None,
        partial_len: None,
    };
    while indexing.output_offset < wanted {
        // Past the end of the input, a chunk is read as silence, the same as
        // `process_all_into_buffer` pads the last one.
        let available = frames - indexing.input_offset;
        let next = resampler.input_frames_next();
        indexing.partial_len = (available < next).then_some(available);
        let (used, written) =
            resampler.process_into_buffer(&input, &mut output, Some(&indexing))?;
        indexing.input_offset = (indexing.input_offset + used).min(frames);
        indexing.output_offset += written;
    }

    stream.truncate(wanted * num_channels);
    stream.drain(..warm_up * unit_out * num_channels);
    Ok(stream)
}

/// Resample every channel of `audio_interleaved` with one resampler.
fn resample_all<F: Float + rubato::Sample>(
    audio_interleaved: &[F],
    num_channels: usize,
    sr_in: u32,
    sr_out: u32,
) -> Result<Vec<F>, ResampleError> {
    let mut resampler = resampler::<F>(num_channels, sr_in, sr_out)?;

    let num_input_frames = audio_interleaved.len() / num_channels;
    let buffer_in = InterleavedSlice::new(audio_interleaved, num_channels, num_input_frames)
        .expect("Should be the right size");

    let num_output_frames = resampler.process_all_needed_output_len(num_input_frames);
    let mut out_slice = vec![F::zero(); num_output_frames * num_channels];
    let mut buffer_out = InterleavedSlice::new_mut(&mut out_slice, num_channels, num_output_frames)
        .expect("should be the right size");

    // process_all_into_buffer returns (input_frames_used, output_frames_written)
    // It already trims the resampler delay internally
    let (_, actual_output_frames) =
        resampler.process_all_into_buffer(&buffer_in, &mut buffer_out, num_input_frames, None)?;

    // Truncate to actual output length
    out_slice.truncate(actual_output_frames * num_channels);
    Ok(out_slice)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Deterministic test signal: a sine per channel plus noise, so every
    /// unit of the resampler carries something different.
    fn signal<F: Float>(frames: usize, channels: usize) -> Vec<F> {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        (0..frames * channels)
            .map(|i| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                let noise = (seed >> 11) as f64 / (1u64 << 53) as f64 - 0.5;
                let (frame, channel) = (i / channels, i % channels);
                let sine = (frame as f64 * 0.013 * (channel + 1) as f64).sin();
                F::from(0.6 * sine + 0.3 * noise).unwrap()
            })
            .collect()
    }

    fn assert_split_matches<F: Float + rubato::Sample + Send + std::fmt::Debug>(
        rates: &[(u32, u32)],
        channel_counts: &[usize],
    ) {
        for &(sr_in, sr_out) in rates {
            for &channels in channel_counts {
                // Up to some hundred units, ending on and off a unit boundary.
                for frames in [1, 99, 4_801, 48_007] {
                    let audio = signal::<F>(frames, channels);
                    let whole = resample_all(&audio, channels, sr_in, sr_out).unwrap();
                    for ranges in [2, 7, 64] {
                        let split =
                            resample_split(&audio, channels, sr_in, sr_out, ranges, 1).unwrap();
                        let Some(split) = split else {
                            // Only output that fits in one unit stays whole.
                            let probe = resampler::<F>(channels, sr_in, sr_out).unwrap();
                            let units = (probe.output_delay() + whole.len() / channels)
                                .div_ceil(probe.fft_size_out());
                            assert!(units < 2, "{frames} frames were not split");
                            continue;
                        };
                        assert!(
                            split.len() == whole.len()
                                && split.iter().zip(&whole).all(|(a, b)| {
                                    a.to_f64().unwrap().to_bits() == b.to_f64().unwrap().to_bits()
                                }),
                            "{sr_in} -> {sr_out}, {channels} ch, {frames} frames, {ranges} ranges"
                        );
                    }
                }
            }
        }
    }

    /// Resampling in ranges of time on separate threads is resampling the
    /// whole input at once, sample for sample, at any length, including
    /// lengths that end mid-unit and inputs shorter than a range.
    #[test]
    fn split_resample_is_bit_identical_to_a_whole_one() {
        let rates = [
            (48_000, 44_100),
            (44_100, 48_000),
            (48_000, 22_050),
            (22_050, 96_000),
        ];
        assert_split_matches::<f32>(&rates, &[1, 2, 3]);
        assert_split_matches::<f64>(&rates[..1], &[2]);
    }

    #[test]
    fn test_resample_preserves_frequency() {
        use super::*;
        use crate::reader::{ReadConfig, read};
        use audio_blocks::{AudioBlock, InterleavedView};

        // Read the test file
        let audio = read::<f32>("test_data/test_4ch.wav", ReadConfig::default()).unwrap();

        assert_eq!(audio.sample_rate, 48000);
        assert_eq!(audio.num_channels, 4);

        // Resample from 48000 Hz to 22050 Hz
        let sr_out = 22050u32;
        let resampled = resample(
            &audio.samples_interleaved,
            audio.num_channels as usize,
            audio.sample_rate,
            sr_out,
            1,
        )
        .unwrap();

        let block = InterleavedView::from_slice(&resampled, audio.num_channels);

        // Expected frames after resampling: 48000 * (22050/48000) = 22050
        let expected_frames = 22050usize;
        assert_eq!(
            block.num_frames(),
            expected_frames,
            "Expected {} frames, got {}",
            expected_frames,
            block.num_frames()
        );

        // Verify sine wave frequencies are preserved after resampling
        // Original frequencies: [440, 554.37, 659.25, 880] Hz
        const FREQUENCIES: [f64; 4] = [440.0, 554.37, 659.25, 880.0];

        // Skip first ~100 samples to avoid any edge effects from resampling
        let start_frame = 100;
        let test_frames = 1000;

        for (ch, &freq) in FREQUENCIES.iter().enumerate() {
            let mut max_error: f32 = 0.0;
            for frame in start_frame..(start_frame + test_frames) {
                let expected =
                    (2.0 * std::f64::consts::PI * freq * frame as f64 / sr_out as f64).sin() as f32;
                let actual = block.sample(ch as u16, frame);
                let error = (actual - expected).abs();
                max_error = max_error.max(error);
            }
            assert!(
                max_error < 0.02,
                "Channel {} ({}Hz): max error {} exceeds threshold",
                ch,
                freq,
                max_error
            );
        }
    }
}
