use std::{f32::consts::TAU, ptr::null_mut, sync::OnceLock};

use windows_sys::Win32::Media::Audio::{
    PlaySoundW, SND_ASYNC, SND_MEMORY, SND_NODEFAULT, SND_NOSTOP,
};

use super::Workspace;

pub(super) enum Cue {
    Finished,
    Update,
    Toggle,
    Copy,
}

impl Workspace {
    pub(super) fn play_cue(&self, cue: Cue) {
        if !self.settings.general().sounds {
            return;
        }
        static FINISHED: OnceLock<Vec<u8>> = OnceLock::new();
        static UPDATE: OnceLock<Vec<u8>> = OnceLock::new();
        static TOGGLE: OnceLock<Vec<u8>> = OnceLock::new();
        static COPY: OnceLock<Vec<u8>> = OnceLock::new();
        let samples = match cue {
            Cue::Finished => FINISHED.get_or_init(|| {
                wave(&[
                    (523.25, 0., 0.18),
                    (659.25, 0.05, 0.2),
                    (783.99, 0.10, 0.23),
                ])
            }),
            Cue::Update => UPDATE.get_or_init(|| {
                wave(&[
                    (440., 0., 0.17),
                    (659.25, 0.072, 0.17),
                    (987.77, 0.14, 0.27),
                ])
            }),
            Cue::Toggle => TOGGLE.get_or_init(|| wave(&[(370., 0., 0.032), (560., 0.021, 0.04)])),
            Cue::Copy => COPY.get_or_init(|| {
                wave(&[
                    (587., 0., 0.055),
                    (698., 0.025, 0.055),
                    (880., 0.051, 0.067),
                ])
            }),
        };
        // The data lives in a static buffer for the duration of asynchronous playback.
        unsafe {
            PlaySoundW(
                samples.as_ptr().cast(),
                null_mut(),
                SND_ASYNC | SND_MEMORY | SND_NODEFAULT | SND_NOSTOP,
            );
        }
    }
}

pub(super) fn stop() {
    unsafe {
        PlaySoundW(std::ptr::null(), null_mut(), 0);
    }
}

fn wave(notes: &[(f32, f32, f32)]) -> Vec<u8> {
    const RATE: u32 = 22_050;
    let duration = notes
        .iter()
        .map(|(_, start, length)| start + length)
        .fold(0., f32::max);
    let count = (duration * RATE as f32).ceil() as u32;
    let bytes = count * 2;
    let mut wave = Vec::with_capacity(44 + bytes as usize);
    wave.extend_from_slice(b"RIFF");
    wave.extend_from_slice(&(36 + bytes).to_le_bytes());
    wave.extend_from_slice(b"WAVEfmt ");
    wave.extend_from_slice(&16u32.to_le_bytes());
    wave.extend_from_slice(&1u16.to_le_bytes());
    wave.extend_from_slice(&1u16.to_le_bytes());
    wave.extend_from_slice(&RATE.to_le_bytes());
    wave.extend_from_slice(&(RATE * 2).to_le_bytes());
    wave.extend_from_slice(&2u16.to_le_bytes());
    wave.extend_from_slice(&16u16.to_le_bytes());
    wave.extend_from_slice(b"data");
    wave.extend_from_slice(&bytes.to_le_bytes());
    for sample in 0..count {
        let time = sample as f32 / RATE as f32;
        let value = notes
            .iter()
            .filter_map(|(frequency, start, length)| {
                let time = time - start;
                if time < 0. || time >= *length {
                    return None;
                }
                let attack = (time / 0.007).min(1.);
                let release = 1. - time / length;
                let phase = TAU * frequency * time;
                Some((phase.sin() + 0.12 * (phase * 2.).sin()) * attack * release.powi(2))
            })
            .sum::<f32>();
        wave.extend_from_slice(&((value * 1050.) as i16).to_le_bytes());
    }
    wave
}
