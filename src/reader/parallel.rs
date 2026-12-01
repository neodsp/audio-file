//! Reading one file as several frame ranges at once.
//!
//! Both decoding paths already read an arbitrary frame range exactly: the wav
//! path by indexing into the file, the general one by seeking a second early,
//! verifying the landing and decoding forward. So a long read can be cut into
//! ranges, read side by side, and joined - and wherever a decoder's output does
//! not depend on where decoding started, the joined ranges are the same audio,
//! sample for sample, as one read through the whole file.
//!
//! That holds for the built-in wav decoder and for the sources the general
//! path lists as `SPLITTABLE` (native FLAC, MP3, and Vorbis in Ogg), which the
//! tests check against a whole read across real seeks. It does not hold
//! everywhere: AAC in MP4, read in ranges, came out different from the whole
//! read some seconds past a range start. So only sources known to qualify are
//! split, and everything else is left to the one-thread read.

use std::fs::File;
use std::path::Path;

use num_traits::Float;

use super::{Decoded, Plan, Position, ReadConfig, ReadError};

/// The shortest range a read is cut into. Every range but the first pays for a
/// seek and a second of decoder warm-up, which this keeps small next to the
/// range itself, and a read shorter than two of them stays on one thread.
const MIN_RANGE_SECS: usize = 10;

/// What a split read needs to know about a file before decoding any of it.
#[derive(Clone, Copy)]
pub(super) struct Source {
    pub(super) sample_rate: u32,
    pub(super) channels: usize,
    /// Frames in the file, as its header declares them.
    pub(super) num_frames: u64,
}

/// `config`'s selection decoded as up to `threads` ranges side by side, or
/// `None` when the read is better made in one piece: a source not known to
/// split exactly, a header that does not say how long the file is, or a read
/// too short to be worth splitting.
pub(super) fn decode<F: Float + Send>(
    path: &Path,
    config: &ReadConfig,
    threads: usize,
) -> Result<Option<Decoded<F>>, ReadError> {
    let Some(source) = splittable(path) else {
        return Ok(None);
    };
    let min_frames = MIN_RANGE_SECS * source.sample_rate as usize;
    decode_split(path, config, source, threads, min_frames)
}

/// The declared shape of `path` if it can be read in split ranges.
///
/// Any failure to tell is `None`: the one-thread read then opens the file
/// itself and reports whatever is wrong with it in its own words.
fn splittable(path: &Path) -> Option<Source> {
    let file = File::open(path).ok()?;
    if let Some(wav) = crate::wav::open_wav(file).ok()? {
        return Some(Source {
            sample_rate: wav.sample_rate,
            channels: wav.num_channels,
            num_frames: wav.num_frames,
        });
    }
    #[cfg(feature = "symphonia")]
    {
        super::general::splittable(path)
    }
    #[cfg(not(feature = "symphonia"))]
    {
        None
    }
}

/// [`decode`] with the range length as a parameter, so the tests can split
/// short fixtures.
pub(super) fn decode_split<F: Float + Send>(
    path: &Path,
    config: &ReadConfig,
    source: Source,
    threads: usize,
    min_frames: usize,
) -> Result<Option<Decoded<F>>, ReadError> {
    // An invalid selection is left to the one-thread read to reject.
    let Ok(plan) = Plan::resolve(source.sample_rate, source.channels, config) else {
        return Ok(None);
    };
    let Ok(total) = usize::try_from(source.num_frames) else {
        return Ok(None);
    };
    let start = plan.start_frame;
    let end = plan.end_frame.map_or(total, |end| end.min(total));
    let len = end.saturating_sub(start);
    let ranges = threads.min(len / min_frames.max(1));
    if ranges < 2 {
        return Ok(None);
    }
    let bounds: Vec<usize> = (0..=ranges).map(|i| start + len * i / ranges).collect();

    let pieces: Vec<Result<Decoded<F>, ReadError>> = std::thread::scope(|scope| {
        let handles: Vec<_> = bounds
            .windows(2)
            .enumerate()
            .map(|(i, range)| {
                let range_config = ReadConfig {
                    start: Position::Frame(range[0]),
                    // The last range ends where the read was asked to, not
                    // where the header says the file does, so a file that is
                    // longer than declared still reads to its end.
                    stop: match i + 1 == ranges {
                        true => config.stop,
                        false => Position::Frame(range[1]),
                    },
                    start_channel: config.start_channel,
                    num_channels: config.num_channels,
                    #[cfg(feature = "resample")]
                    sample_rate: None,
                    threads: None,
                };
                scope.spawn(move || super::decode_sequential::<F>(path, &range_config))
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| {
                handle
                    .join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
            })
            .collect()
    });

    let pieces = pieces.into_iter().collect::<Result<Vec<_>, _>>()?;
    // The split points are frame positions at the declared rate. For every
    // splittable source that is the rate the bitstream itself declares, so the
    // decoded rate agrees; should it ever not, the split was not the read that
    // was asked for, and it is made again in one piece.
    if pieces
        .iter()
        .any(|piece| piece.sample_rate != source.sample_rate)
    {
        return Ok(None);
    }
    let total_samples: usize = pieces.iter().map(|piece| piece.samples.len()).sum();
    let mut pieces = pieces.into_iter();
    let Some(mut joined) = pieces.next() else {
        return Ok(None);
    };
    joined
        .samples
        .reserve_exact(total_samples - joined.samples.len());
    for piece in pieces {
        joined.samples.extend_from_slice(&piece.samples);
    }
    Ok(Some(joined))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn bits<F: Float>(samples: &[F]) -> Vec<u64> {
        samples
            .iter()
            .map(|s| s.to_f64().unwrap().to_bits())
            .collect()
    }

    /// Selections to read each fixture with: whole, frame and time bounds on
    /// both sides of the one-second seek threshold, a stop past the end, and
    /// a channel selection.
    fn selections(channels: usize) -> Vec<ReadConfig> {
        let mut configs = vec![
            ReadConfig::default(),
            ReadConfig {
                start: Position::Frame(12_345),
                stop: Position::Frame(250_001),
                ..Default::default()
            },
            ReadConfig {
                start: Position::Time(Duration::from_millis(1_500)),
                ..Default::default()
            },
            ReadConfig {
                stop: Position::Frame(10_000_000),
                ..Default::default()
            },
        ];
        if channels > 1 {
            configs.push(ReadConfig {
                start_channel: Some(1),
                num_channels: Some(1),
                ..Default::default()
            });
        }
        configs
    }

    /// Joined range reads are the whole read, sample for sample.
    fn assert_splits_exactly(path: &str) {
        let path = Path::new(path);
        let source = splittable(path).unwrap_or_else(|| panic!("{path:?} should split"));
        for config in selections(source.channels) {
            let whole = super::super::decode_sequential::<f32>(path, &config).unwrap();
            for ranges in [2, 3, 7] {
                let split = decode_split::<f32>(path, &config, source, ranges, 1).unwrap();
                // A selection with fewer frames than ranges (past the end of
                // a short fixture, say) has nothing to split.
                let Some(split) = split else {
                    assert!(
                        whole.samples.len() / whole.num_channels < ranges,
                        "{path:?} was not split into {ranges}"
                    );
                    continue;
                };
                assert_eq!(split.sample_rate, whole.sample_rate);
                assert_eq!(split.num_channels, whole.num_channels);
                assert_eq!(
                    bits(&split.samples),
                    bits(&whole.samples),
                    "{path:?} in {ranges} ranges, from {:?} to {:?}, channels {:?}+{:?}",
                    config.start,
                    config.stop,
                    config.start_channel,
                    config.num_channels,
                );
            }
        }
    }

    #[test]
    fn wav_splits_exactly() {
        assert_splits_exactly("test_data/test_4ch.wav");
        assert_splits_exactly("test_data/test_1ch.wav");
    }

    #[cfg(any(feature = "all-codecs", feature = "flac"))]
    #[test]
    fn flac_splits_exactly() {
        assert_splits_exactly("test_data/test_stereo_6s.flac");
    }

    #[cfg(any(feature = "all-codecs", feature = "mp3"))]
    #[test]
    fn mp3_splits_exactly() {
        assert_splits_exactly("test_data/test_stereo_6s.mp3");
    }

    #[cfg(any(feature = "all-codecs", all(feature = "ogg", feature = "vorbis")))]
    #[test]
    fn ogg_vorbis_splits_exactly() {
        assert_splits_exactly("test_data/test_stereo_6s.ogg");
    }

    /// Matroska is not on the list, whatever the codec inside.
    #[cfg(feature = "all-codecs")]
    #[test]
    fn other_sources_are_read_in_one_piece() {
        for path in ["test_data/test_flac_48k.mka", "test_data/test_vorbis.mka"] {
            assert!(splittable(Path::new(path)).is_none(), "{path}");
        }
        assert!(splittable(Path::new("test_data/does-not-exist.flac")).is_none());
    }

    /// Ranges are at least ten seconds, so a six-second file stays whole.
    #[cfg(any(feature = "all-codecs", feature = "flac"))]
    #[test]
    fn short_reads_stay_on_one_thread() {
        let decoded = decode::<f32>(
            Path::new("test_data/test_stereo_6s.flac"),
            &ReadConfig::default(),
            8,
        )
        .unwrap();
        assert!(decoded.is_none());
    }

    /// The public read with threads, resampling included, is the read
    /// without, for one channel and for several.
    #[cfg(feature = "resample")]
    #[test]
    fn read_with_threads_matches_one_thread() {
        use std::num::NonZeroUsize;
        for path in ["test_data/test_4ch.wav", "test_data/test_1ch.wav"] {
            let config = |threads| ReadConfig {
                sample_rate: Some(44_100),
                threads: NonZeroUsize::new(threads),
                ..Default::default()
            };
            let one = super::super::read::<f32>(path, config(1)).unwrap();
            for threads in [2, 3, 4] {
                let many = super::super::read::<f32>(path, config(threads)).unwrap();
                assert_eq!(many.sample_rate, one.sample_rate);
                assert_eq!(many.num_channels, one.num_channels);
                assert_eq!(
                    bits(&many.samples_interleaved),
                    bits(&one.samples_interleaved),
                    "{path} on {threads} threads"
                );
            }
        }
    }
}
