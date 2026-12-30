//! First launch runs on the same event loop as the overlay, before model loading.
use std::time::{Duration, Instant};

use speechcore::{BackendType, SpeechConfig, TranscriptionBackend};
use winit::{
    application::ApplicationHandler,
    event::{ElementState, MouseButton, WindowEvent},
    event_loop::{run_on_demand::EventLoopExtRunOnDemand, ActiveEventLoop, ControlFlow, EventLoop},
    keyboard::{Key, NamedKey},
    window::WindowId,
};

use super::{model::Change, view, AppConfig, Canvas};
use crate::ui::{
    app::settings_attributes,
    cursor_overlay::PRESETS,
    gpu_utils::Gpu,
    shapes::{glass, Ui, INK, INK_2, RAISED, SLATE, SUNK},
    text_renderer::TextRenderer,
};

/// Returns false when the user quits without creating a configuration.
pub fn first_run(events: &mut EventLoop) -> anyhow::Result<bool> {
    let gpu = Gpu::new().map_err(anyhow::Error::msg)?;
    let hw = crate::hardware::probe();
    let mut setup = Setup {
        gpu,
        canvas: None,
        result: Ok(false),
        page: Page {
            device: hw.summary_line(),
            multilingual: false,
            selected: 0,
            times: [None; PRESETS.len()],
            test: None,
            progress: tokio::sync::watch::channel(String::new()).1,
            message: String::new(),
            targets: Vec::new(),
            hover: None,
        },
    };
    if setup.page.choices().is_empty() {
        // CTranslate2 has no quick menu preset.
        if cfg!(feature = "backend-ctranslate2") {
            let mut config = AppConfig::default();
            config.backend_config.backend = BackendType::CTranslate2;
            crate::config::write_app_config(&config).map_err(anyhow::Error::msg)?;
            return Ok(true);
        }
        anyhow::bail!("This build has no transcription backend");
    }
    setup.page.selected = setup.page.recommend();
    events.run_app_on_demand(&mut setup)?;
    setup.result
}

struct Setup {
    gpu: Gpu,
    canvas: Option<Canvas>,
    page: Page,
    result: anyhow::Result<bool>,
}

#[derive(Clone, Copy, PartialEq)]
enum Action {
    Language(bool),
    Model(usize),
    Test,
    Start,
    Quit,
}

struct Page {
    device: String,
    multilingual: bool,
    selected: usize,
    times: [Option<Duration>; PRESETS.len()],
    test: Option<tokio::task::JoinHandle<anyhow::Result<Duration>>>,
    progress: tokio::sync::watch::Receiver<String>,
    message: String,
    targets: Vec<([f32; 4], Action)>,
    hover: Option<Action>,
}

impl Page {
    fn choices(&self) -> Vec<usize> {
        PRESETS
            .iter()
            .enumerate()
            .filter_map(|(i, p)| {
                let enabled = match p.backend {
                    BackendType::Granite => cfg!(feature = "backend-granite"),
                    BackendType::Moonshine => cfg!(feature = "backend-moonshine"),
                    BackendType::Parakeet => cfg!(feature = "backend-parakeet"),
                    BackendType::WhisperCpp => cfg!(feature = "backend-whisper-cpp"),
                    BackendType::Nemotron => cfg!(feature = "backend-nemotron"),
                    BackendType::TinyAsr => cfg!(feature = "backend-tinyasr"),
                    BackendType::CTranslate2 => false,
                };
                (enabled
                    && (!self.multilingual
                        || !(p.backend == BackendType::Moonshine || p.model.ends_with("-v2"))))
                .then_some(i)
            })
            .collect()
    }

    fn recommend(&self) -> usize {
        let choices = self.choices();
        let tested: Vec<_> = choices
            .iter()
            .filter_map(|&i| self.times[i].map(|t| (t, i)))
            .collect();
        if tested.len() >= 2 {
            return tested.iter().min().unwrap().1;
        }
        let hw = crate::hardware::probe();
        let whisper_gpu = hw
            .speech_gpu_availability(BackendType::WhisperCpp)
            .is_available();
        let parakeet_gpu = hw
            .speech_gpu_availability(BackendType::Parakeet)
            .is_available();
        let preferred = if whisper_gpu && self.multilingual {
            BackendType::WhisperCpp
        } else if num_cpus::get() < 4 && !self.multilingual {
            BackendType::Moonshine
        } else if parakeet_gpu {
            BackendType::Parakeet
        } else {
            BackendType::Granite
        };
        choices
            .iter()
            .copied()
            .find(|&i| PRESETS[i].backend == preferred)
            .unwrap_or(choices[0])
    }

    fn gpu_plan(&self) -> crate::hardware::GpuPlan {
        let preset = &PRESETS[self.selected];
        let defaults = AppConfig::default();
        crate::hardware::probe().plan_gpu(
            preset.backend,
            preset.model,
            defaults.backend_config.quantization_level,
        )
    }

    fn config(&self) -> AppConfig {
        let mut config = AppConfig::default();
        config.general_config.language = if self.multilingual { "auto" } else { "en" }.into();
        let plan = self.gpu_plan();
        config.backend_config.gpu_enabled = plan.speech_gpu;
        config.enhancement_config.gpu_enabled = plan.magic_gpu;
        Change::Preset(self.selected).apply(&mut config);
        config
    }

    fn hit(&self, x: f32, y: f32) -> Option<Action> {
        self.targets.iter().find_map(|&([l, t, w, h], action)| {
            (x >= l && x < l + w && y >= t && y < t + h).then_some(action)
        })
    }

    fn draw(&mut self, text: &mut TextRenderer, sf: f32) -> view::Frame {
        let mut frame = view::Frame::default();
        let mut ui = Ui {
            sf,
            alpha: 1.0,
            shapes: &mut frame.shapes,
            labels: &mut frame.layers[0].labels,
            text,
            clip: None,
        };
        let px = |x: f32| (view::MARGIN + x) * sf;
        let rect = |x, y, w: f32, h: f32| [px(x), px(y), w * sf, h * sf];
        ui.shapes.push(glass(
            px(view::WIDTH / 2.),
            px(view::HEIGHT / 2.),
            view::WIDTH * sf / 2.,
            view::HEIGHT * sf / 2.,
            22. * sf,
            view::MARGIN * sf,
            0.96,
            0.,
            1.,
        ));
        self.targets.clear();
        let mut buttons = Vec::new();
        let mut button = |ui: &mut Ui, r, name, active, action| {
            view::button(ui, r, name, active, self.hover == Some(action));
            buttons.push((r, action));
        };
        ui.label_top("Set up Sonori", px(32.), px(22.), 26., true, INK, 1.);
        button(
            &mut ui,
            rect(710., 24., 78., 32.),
            "Quit",
            false,
            Action::Quit,
        );
        let device = fit(&mut ui, &self.device, 13., 650. * sf);
        ui.label_top(&device, px(33.), px(63.), 13., false, INK_2, 1.);
        ui.label("Speech language", px(33.), px(113.), 14., true, INK, 1.);
        button(
            &mut ui,
            rect(203., 96., 102., 34.),
            "English",
            !self.multilingual,
            Action::Language(false),
        );
        if cfg!(any(
            feature = "backend-granite",
            feature = "backend-parakeet",
            feature = "backend-nemotron",
            feature = "backend-tinyasr",
            feature = "backend-whisper-cpp"
        )) {
            button(
                &mut ui,
                rect(315., 96., 148., 34.),
                "Auto detect",
                self.multilingual,
                Action::Language(true),
            );
        }
        let choices = self.choices();
        let best = self.recommend();
        let compared = choices.iter().filter(|&&i| self.times[i].is_some()).count() >= 2;
        let pitch = if choices.len() > 6 { 36. } else { 43. };
        let row_h = pitch - 5.;
        for (row, i) in choices.into_iter().enumerate() {
            let p = &PRESETS[i];
            let y = 148. + row as f32 * pitch;
            let cy = y + row_h / 2.;
            let r = rect(32., y, 756., row_h);
            let active = self.selected == i;
            ui.panel(
                r,
                10.,
                if active { RAISED } else { SUNK },
                if active || self.hover == Some(Action::Model(i)) {
                    1.
                } else {
                    0.48
                },
            );
            if active {
                view::ring(&mut ui, r, 10., 1.5, [SLATE[0], SLATE[1], SLATE[2], 1.]);
            }
            ui.label(p.name, px(47.), px(cy), 14., true, INK, 1.);
            ui.label(p.detail, px(207.), px(cy), 13., false, INK_2, 1.);
            if i == best {
                ui.label(
                    if compared {
                        "Fastest tested"
                    } else {
                        "Recommended"
                    },
                    px(535.),
                    px(cy),
                    12.5,
                    true,
                    SLATE,
                    1.,
                );
            }
            if let Some(time) = self.times[i] {
                ui.label(
                    &format!("{} ms", time.as_millis()),
                    px(687.),
                    px(cy),
                    12.5,
                    true,
                    INK,
                    1.,
                );
            }
            self.targets.push((r, Action::Model(i)));
        }
        let plan = self.gpu_plan();
        let mode = if plan.speech_gpu { "GPU" } else { "CPU" };
        let note = if self.message.is_empty() {
            format!(
                "{} on {}   ·   Sonori downloads the model when you test or start.",
                PRESETS[self.selected].name, mode
            )
        } else {
            self.message.clone()
        };
        let note = fit(&mut ui, &note, 13.5, 750. * sf);
        ui.label_top(&note, px(33.), px(410.), 13.5, false, INK, 1.);
        let gpu_notice = fit(&mut ui, &plan.notice, 12.5, 750. * sf);
        let notice_color = if plan.vram_tight { SLATE } else { INK_2 };
        ui.label_top(
            &gpu_notice,
            px(33.),
            px(434.),
            12.5,
            false,
            notice_color,
            1.,
        );
        ui.label_top(
            "Compare speed on a 5.4-second English recording. The test keeps your microphone off.",
            px(33.),
            px(458.),
            12.5,
            false,
            INK_2,
            1.,
        );
        ui.label(
            "Change these choices later in Settings.",
            px(33.),
            px(510.),
            13.,
            false,
            INK_2,
            1.,
        );
        if self.test.is_none() {
            button(
                &mut ui,
                rect(477., 490., 142., 40.),
                "Test speed",
                false,
                Action::Test,
            );
            button(
                &mut ui,
                rect(631., 490., 157., 40.),
                "Start Sonori",
                true,
                Action::Start,
            );
        } else {
            ui.label("Testing model…", px(640.), px(510.), 14., true, INK, 1.);
        }
        self.targets.extend(buttons);
        frame.layers[0]
            .batches
            .push((0..frame.shapes.len() as u32, None));
        frame
    }
}

fn fit(ui: &mut Ui, text: &str, size: f32, width: f32) -> String {
    let mut line: String = text.chars().take(180).collect();
    while ui.measure(&line, size, false) > width && !line.is_empty() {
        line.pop();
    }
    line
}

impl ApplicationHandler for Setup {
    fn can_create_surfaces(&mut self, events: &dyn ActiveEventLoop) {
        if self.canvas.is_some() {
            return;
        }
        let attrs = settings_attributes(events, None).with_title("Set up Sonori");
        match events
            .create_window(attrs)
            .map_err(|e| e.to_string())
            .and_then(|w| Canvas::new(w, &self.gpu, &mut None))
        {
            Ok(canvas) => self.canvas = Some(canvas),
            Err(error) => {
                self.result = Err(anyhow::Error::msg(error));
                events.exit();
            }
        }
    }

    fn about_to_wait(&mut self, events: &dyn ActiveEventLoop) {
        let page = &mut self.page;
        let Some(test) = &page.test else {
            events.set_control_flow(ControlFlow::Wait);
            return;
        };
        if !test.is_finished() {
            if page.progress.has_changed().unwrap_or(false) {
                page.message = page.progress.borrow_and_update().clone();
                if let Some(canvas) = &self.canvas {
                    canvas.window.request_redraw();
                }
            }
            events.set_control_flow(ControlFlow::wait_duration(Duration::from_millis(100)));
            return;
        }
        let result = pollster::block_on(page.test.take().unwrap())
            .map_err(anyhow::Error::from)
            .and_then(|r| r);
        match result {
            Ok(time) => {
                page.times[page.selected] = Some(time);
                page.message = format!(
                    "{} processed the sample in {} ms. Test another model or start Sonori.",
                    PRESETS[page.selected].name,
                    time.as_millis()
                );
            }
            Err(error) => {
                eprintln!("Setup speed test failed: {error:#}");
                page.message = format!("Try again or select another model. {error}");
            }
        }
        if let Some(canvas) = &self.canvas {
            canvas.window.request_redraw();
        }
    }

    fn window_event(&mut self, events: &dyn ActiveEventLoop, id: WindowId, event: WindowEvent) {
        let Some(canvas) = &mut self.canvas else {
            return;
        };
        if canvas.window.id() != id {
            return;
        }
        let page = &mut self.page;
        let action = match event {
            WindowEvent::CloseRequested => Some(Action::Quit),
            WindowEvent::RedrawRequested => {
                let sf = canvas.window.scale_factor() as f32;
                canvas.draw(|text| page.draw(text, sf));
                return;
            }
            WindowEvent::SurfaceResized(size) => {
                canvas.resize(size.width, size.height);
                return;
            }
            WindowEvent::PointerMoved { position, .. } => {
                let hit = page.hit(position.x as f32, position.y as f32);
                if page.hover != hit {
                    page.hover = hit;
                    canvas.window.request_redraw();
                }
                return;
            }
            WindowEvent::PointerButton {
                state: ElementState::Pressed,
                position,
                button,
                ..
            } if button.mouse_button() == MouseButton::Left => {
                page.hit(position.x as f32, position.y as f32)
            }
            WindowEvent::KeyboardInput { event, .. }
                if event.state == ElementState::Pressed && !event.repeat =>
            {
                match event.logical_key {
                    Key::Named(NamedKey::Escape) => Some(Action::Quit),
                    Key::Named(NamedKey::Enter) => Some(Action::Start),
                    Key::Named(NamedKey::ArrowDown | NamedKey::ArrowUp) => {
                        let choices = page.choices();
                        let index = choices
                            .iter()
                            .position(|&i| i == page.selected)
                            .unwrap_or_default();
                        let offset = if event.logical_key == Key::Named(NamedKey::ArrowDown) {
                            1
                        } else {
                            choices.len() - 1
                        };
                        Some(Action::Model(choices[(index + offset) % choices.len()]))
                    }
                    Key::Named(NamedKey::ArrowRight) => Some(Action::Language(true)),
                    Key::Named(NamedKey::ArrowLeft) => Some(Action::Language(false)),
                    Key::Character(ref key) if key.eq_ignore_ascii_case("t") => Some(Action::Test),
                    _ => None,
                }
            }
            _ => None,
        };
        let Some(action) = action else {
            return;
        };
        if action == Action::Quit {
            if let Some(test) = page.test.take() {
                test.abort();
            }
            events.exit();
            return;
        }
        if page.test.is_some() {
            return;
        }
        page.message.clear();
        match action {
            Action::Language(auto) => {
                page.multilingual = auto;
                if page.choices().is_empty() {
                    page.multilingual = false;
                }
                page.selected = page.recommend();
            }
            Action::Model(i) => page.selected = i,
            Action::Test => {
                page.message = format!(
                    "Preparing {}. The first download may take a few minutes.",
                    PRESETS[page.selected].name
                );
                let (tx, rx) = tokio::sync::watch::channel(String::new());
                page.progress = rx;
                page.test = Some(tokio::spawn(benchmark(page.config().into(), tx)));
            }
            Action::Start => {
                if crate::config::config_path().is_some_and(|p| p.exists()) {
                    page.message =
                        "Another launch created your settings. Quit and reopen Sonori.".into();
                } else if let Err(error) = crate::config::write_app_config(&page.config()) {
                    page.message = error;
                } else {
                    self.result = Ok(true);
                    events.exit();
                }
            }
            Action::Quit => unreachable!(),
        }
        canvas.window.request_redraw();
    }
}

async fn benchmark(
    config: SpeechConfig,
    progress: tokio::sync::watch::Sender<String>,
) -> anyhow::Result<Duration> {
    let backend = &config.backend_config;
    let path = speechcore::resolve_model_path_with_progress(
        &config.general_config.model,
        backend.backend,
        &backend.quantization_level,
        Some(&|fraction| {
            let _ = progress.send(format!(
                "Downloading model   ·   Current file {:.0}%",
                fraction * 100.
            ));
        }),
    )
    .await?;
    let _ = progress.send("Loading the model and running the speed test…".into());
    let runtime = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || {
        let backend = runtime.block_on(speechcore::create_backend(
            config.backend_config.backend,
            path,
            &config.backend_config,
        ))?;
        // Mono 16 kHz PCM from espeak-ng. Exclude provisioning and warm-up from the time.
        let audio: Vec<_> = include_bytes!("../../../assets/setup.pcm")
            .chunks_exact(2)
            .map(|pair| i16::from_le_bytes([pair[0], pair[1]]) as f32 / 32768.)
            .collect();
        let common = &config.common_transcription_options;
        let infer = || match &backend {
            #[cfg(feature = "backend-granite")]
            TranscriptionBackend::Granite(m) => m.transcribe(&audio, "en", common, 16000),
            #[cfg(feature = "backend-tinyasr")]
            TranscriptionBackend::TinyAsr(m) => m.transcribe(&audio, "en", common, 16000),
            #[cfg(feature = "backend-moonshine")]
            TranscriptionBackend::Moonshine(m) => {
                m.transcribe(&audio, "en", common, &config.moonshine_options, 16000)
            }
            #[cfg(feature = "backend-parakeet")]
            TranscriptionBackend::Parakeet(m) => {
                m.transcribe(&audio, "en", common, &config.parakeet_options, 16000)
            }
            #[cfg(feature = "backend-nemotron")]
            TranscriptionBackend::Nemotron(m) => {
                m.transcribe(&audio, "en-US", common, &config.nemotron_options, 16000)
            }
            #[cfg(feature = "backend-whisper-cpp")]
            TranscriptionBackend::WhisperCpp(m) => {
                m.transcribe(&audio, "en", common, &config.whisper_cpp_options, 16000)
            }
            #[cfg(feature = "backend-ctranslate2")]
            TranscriptionBackend::CTranslate2(m) => {
                m.transcribe(&audio, "en", common, &config.ctranslate2_options, 16000)
            }
        };
        infer()?;
        let start = Instant::now();
        let text = infer()?;
        anyhow::ensure!(!text.trim().is_empty(), "The model returned no words.");
        Ok(start.elapsed())
    })
    .await?
}
