use crate::config::SoundConfig;
use crate::sound_generator::{SoundGenerator, SoundType};
use anyhow::Result;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use parking_lot::Mutex;
use speechcore::{FeedbackEvent, FeedbackSink};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::Duration;

/// Pause the silent output stream after this idle span so the audio server does
/// not keep running callbacks indefinitely.
const IDLE_PAUSE_AFTER: Duration = Duration::from_secs(10);

pub struct SoundPlayer {
    sound_tx: mpsc::Sender<(SoundType, f32)>,
    enabled: Arc<AtomicBool>,
    volume: Arc<Mutex<f32>>,
}

impl SoundPlayer {
    pub fn new(config: &SoundConfig) -> Result<Arc<Self>> {
        let (sound_tx, sound_rx) = mpsc::channel::<(SoundType, f32)>();
        let enabled = Arc::new(AtomicBool::new(config.enabled));
        let volume = Arc::new(Mutex::new(config.volume));

        // Use a dedicated blocking thread for sound playback (CPAL streams are not Send)
        std::thread::spawn(move || Self::run(sound_rx));

        Ok(Arc::new(Self {
            sound_tx,
            enabled,
            volume,
        }))
    }

    pub fn play(&self, sound_type: SoundType) {
        if !self.enabled.load(Ordering::Relaxed) {
            return;
        }

        let volume = *self.volume.lock();
        let _ = self.sound_tx.send((sound_type, volume));
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Relaxed);
    }

    pub fn set_volume(&self, volume: f32) {
        *self.volume.lock() = volume.clamp(0.0, 1.0);
    }

    // One stream stays open across cues so slow sinks (Bluetooth) do not lose
    // playback when closing an ALSA PCM, and pauses after idle silence.
    // A stream that reports an error is rebuilt on the next cue.
    fn run(sound_rx: mpsc::Receiver<(SoundType, f32)>) {
        let failed = Arc::new(AtomicBool::new(false));
        // Open at startup, so a slow sink is awake before the first cue.
        let mut output = Self::open_output(failed.clone())
            .map_err(|e| eprintln!("Sound playback unavailable: {}", e))
            .ok();
        let mut paused = false;
        let mut can_pause = true;

        loop {
            let cue = if output.is_some() && !paused && can_pause {
                match sound_rx.recv_timeout(IDLE_PAUSE_AFTER) {
                    Ok(cue) => cue,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        if let Some(active) = &output {
                            let idle = active.queue.lock().is_empty();
                            if idle && !failed.load(Ordering::Relaxed) {
                                if active.stream.pause().is_ok() {
                                    paused = true;
                                } else {
                                    // Some ALSA plugins do not support pause; stop retrying.
                                    can_pause = false;
                                }
                            }
                        }
                        continue;
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            } else {
                match sound_rx.recv() {
                    Ok(cue) => cue,
                    Err(_) => break,
                }
            };

            let (sound_type, volume) = cue;
            if failed.swap(false, Ordering::Relaxed) {
                output = None;
                paused = false;
            }
            if paused {
                if let Some(active) = &output {
                    if active.stream.play().is_ok() {
                        paused = false;
                    } else {
                        output = None;
                        paused = false;
                    }
                }
            }
            if output.is_none() {
                match Self::open_output(failed.clone()) {
                    Ok(opened) => {
                        output = Some(opened);
                        paused = false;
                        can_pause = true;
                    }
                    Err(e) => {
                        eprintln!("Sound playback unavailable: {}", e);
                        continue;
                    }
                }
            }
            if let Some(output) = &output {
                let mut pending = output.queue.lock();
                pending.extend(
                    output
                        .generator
                        .generate(sound_type)
                        .iter()
                        .map(|s| s * volume),
                );
            }
        }
    }

    fn open_output(failed: Arc<AtomicBool>) -> Result<CueOutput> {
        let host = cpal::default_host();
        let device = host
            .default_output_device()
            .ok_or_else(|| anyhow::anyhow!("no audio output device"))?;
        let config = device.default_output_config()?;
        let sample_rate = config.sample_rate().0;
        let channels = config.channels() as usize;
        let generator = SoundGenerator::new(sample_rate);

        // Mono samples pending playback; the callback writes each one to every channel.
        let queue: Arc<Mutex<VecDeque<f32>>> = Arc::new(Mutex::new(VecDeque::new()));
        let queue_cb = queue.clone();

        let stream = device.build_output_stream(
            &config.into(),
            move |data: &mut [f32], _: &cpal::OutputCallbackInfo| {
                // try_lock: never block the audio thread; a missed period plays silence.
                let mut pending = queue_cb.try_lock();
                for frame in data.chunks_mut(channels) {
                    let sample = pending.as_mut().and_then(|q| q.pop_front()).unwrap_or(0.0);
                    frame.fill(sample);
                }
            },
            move |err| {
                if !failed.swap(true, Ordering::Relaxed) {
                    eprintln!("Audio stream error: {}; reopening on the next cue", err);
                }
            },
            None,
        )?;
        stream.play()?;

        Ok(CueOutput {
            stream,
            queue,
            generator,
        })
    }
}

/// An open output stream and the queue its callback plays from.
struct CueOutput {
    stream: cpal::Stream,
    queue: Arc<Mutex<VecDeque<f32>>>,
    generator: SoundGenerator,
}

impl FeedbackSink for SoundPlayer {
    fn play(&self, event: FeedbackEvent) {
        let sound_type = match event {
            FeedbackEvent::RecordStart => SoundType::RecordStart,
            FeedbackEvent::RecordStop => SoundType::RecordStop,
            FeedbackEvent::SessionStart => SoundType::SessionStart,
            FeedbackEvent::SessionComplete => SoundType::SessionComplete,
            FeedbackEvent::SessionCancel => SoundType::SessionCancel,
        };

        self.play(sound_type);
    }
}
