//! Cutting a long take into pieces at its pauses.
//!
//! A Whisper server decodes a take in blind 30-second windows and prompts each
//! window with its own earlier text, so it loses words at the cuts and can
//! loop on a repeated phrase. One short piece per request avoids both
//! (`docs/design.md`, "Transcription").

use std::ops::Range;

/// The longest piece sent as one request.
pub(super) const MAX_SECONDS: usize = 28;
/// The shortest distance from the previous cut to the next one.
const MIN_SECONDS: usize = 10;
/// The shortest tail left after the last cut: a sliver of near-silence makes
/// Whisper invent a phrase.
const TAIL_SECONDS: usize = 5;
/// 20 ms frames.
const FRAMES_PER_SECOND: usize = 50;
/// 100 ms of sound: this many 20 ms frames, counted together, at or above
/// the take's quiet threshold.
const SOUND_FRAMES: usize = 5;
/// A pause must last at least 200 ms to be chosen.
const MIN_PAUSE_FRAMES: usize = 10;
/// The radius of the 300 ms window averaged around a candidate frame when no
/// pause qualifies.
const QUIET_RADIUS: usize = 7;
/// A frame is quiet when its level is under this share of the way from the
/// take's floor to its speech level.
const QUIET_SHARE: f32 = 0.3;

/// Each piece of `samples` in order: its sample range and whether it is posted
/// (at least 100 ms of sound frames, counted together; a piece that is not is
/// not posted, because Whisper answers silence with invented words). Every
/// sample belongs to one piece; a short take comes back as one posted piece.
pub(crate) fn pieces(samples: &[f32], rate: u32) -> Vec<(Range<usize>, bool)> {
    let rate = rate as usize;
    let max_piece = MAX_SECONDS * rate;
    if rate == 0 || samples.len() <= max_piece {
        return vec![(0..samples.len(), true)];
    }
    let frame_len = (rate / FRAMES_PER_SECOND).max(1);
    let levels: Vec<f32> = samples.chunks(frame_len).map(frame_level).collect();
    let quiet_below = quiet_threshold(&levels);
    let min_gap = MIN_SECONDS * rate;
    let tail = TAIL_SECONDS * rate;
    let mut bounds = vec![0usize];
    let mut last = 0usize;
    while samples.len() - last > max_piece {
        let end = samples.len() - last - tail;
        let lo = (last + min_gap).div_ceil(frame_len);
        let hi = (last + max_piece.min(end)).div_ceil(frame_len);
        let cut = longest_pause(&levels, quiet_below, lo, hi)
            .unwrap_or_else(|| quietest(&levels, lo, hi));
        last = cut * frame_len;
        bounds.push(last);
    }
    bounds.push(samples.len());
    bounds
        .windows(2)
        .map(|pair| {
            let range = pair[0]..pair[1];
            let first = range.start / frame_len;
            let end = range.end.div_ceil(frame_len).min(levels.len());
            let sound = levels[first.min(end)..end]
                .iter()
                .filter(|&&level| level >= quiet_below)
                .count();
            (range, sound >= SOUND_FRAMES)
        })
        .collect()
}

/// One 20 ms frame's RMS level in dBFS. Digital silence stays at one 16-bit
/// step so the logarithm is finite.
fn frame_level(frame: &[f32]) -> f32 {
    let mean_square = frame.iter().map(|sample| sample * sample).sum::<f32>() / frame.len() as f32;
    20.0 * mean_square.sqrt().max(1.0 / 32_768.0).log10()
}

/// The take's floor plus 30 % of the gap to its speech level, taken from the
/// 10th and 90th percentile frame levels: a quieter microphone moves both.
fn quiet_threshold(levels: &[f32]) -> f32 {
    let mut sorted = levels.to_vec();
    sorted.sort_unstable_by(f32::total_cmp);
    let floor = sorted[levels.len() / 10];
    let speech = sorted[levels.len() * 9 / 10];
    QUIET_SHARE.mul_add(speech - floor, floor)
}

/// The middle frame of the longest run of quiet frames in `lo..hi`, when a
/// run lasts at least 200 ms.
fn longest_pause(levels: &[f32], threshold: f32, lo: usize, hi: usize) -> Option<usize> {
    let mut longest = 0;
    let mut middle = None;
    let mut at = lo;
    while at < hi {
        if levels[at] >= threshold {
            at += 1;
            continue;
        }
        let mut end = at + 1;
        while end < hi && levels[end] < threshold {
            end += 1;
        }
        if end - at > longest {
            longest = end - at;
            middle = Some(at + (end - at) / 2);
        }
        at = end;
    }
    (longest >= MIN_PAUSE_FRAMES).then_some(middle).flatten()
}

/// The frame in `lo..hi` whose 300 ms window, centred on it, holds the least
/// energy. Ties go to the earliest frame.
fn quietest(levels: &[f32], lo: usize, hi: usize) -> usize {
    let power: Vec<f32> = levels.iter().map(|&db| 10.0_f32.powf(db / 10.0)).collect();
    let mut best = lo;
    let mut least = f32::INFINITY;
    for at in lo..hi {
        let from = at.saturating_sub(QUIET_RADIUS);
        let to = (at + QUIET_RADIUS + 1).min(power.len());
        let total: f32 = power[from..to].iter().sum();
        if total < least {
            least = total;
            best = at;
        }
    }
    best
}
