use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

// Use library modules (the binary should not redeclare modules)
use sonori::config::{read_app_config_with_path, AppConfig, OutputMode};
use sonori::copy;
use sonori::hotkey::{HotkeyState, SharedHotkeyState};
use sonori::input_method;
use sonori::ipc::{self, AppCommand, IpcCommand};
use sonori::paste_check;
use sonori::portal_input;
use sonori::sound_player::SoundPlayer;
use sonori::system_tray;
use sonori::ui;
use speechcore::{
    FeedbackEvent, FeedbackSink, RealTimeTranscriber, SpeechConfig, TranscriptionMode,
};

// Binary-specific modules (not in library)
mod global_shortcuts;

use ashpd::register_host_app;
use ashpd::AppID;
use clap::{Parser, Subcommand, ValueEnum};
use std::time::Duration;
use tracing_subscriber::EnvFilter;

/// Silero VAD v5.1.2, MIT license (assets/models/silero_vad.LICENSE).
const BUNDLED_SILERO_VAD: &[u8] = include_bytes!("../assets/models/silero_vad.onnx");

#[derive(Debug, Clone, ValueEnum)]
enum TranscriptionModeArg {
    Realtime,
    Manual,
}

/// IPC subcommands for controlling a running Sonori instance
#[derive(Subcommand, Debug)]
enum Command {
    /// Toggle recording (start if stopped, stop if recording)
    Toggle,
    /// Start a recording session
    Start,
    /// Stop the current recording session
    Stop,
    /// Cancel the current session without processing
    Cancel,
    /// Get current status as JSON
    Status,
    /// Switch transcription mode
    SwitchMode {
        /// Mode to switch to: "manual" or "realtime"
        mode: String,
    },
    /// Copy the last transcript to the clipboard
    CopyLast,
    /// Copy the most recent transcript before Magic Mode
    CopyOriginal,
    /// Paste the last transcript again
    PasteLast,
    /// Turn Magic Mode on or off
    Magic,
    /// Set the transcription language, e.g. "en" or "de"
    Language {
        /// Language code
        code: String,
    },
    /// Open or close the cursor-mode menu
    Menu,
    /// Open the Settings window
    Settings {
        /// Section to show: general, speech, microphone, look, words, or advanced
        section: Option<String>,
    },
    /// Check what Sonori needs from this system and print a report
    Doctor,
}

#[derive(Parser)]
#[command(name = "sonori")]
#[command(about = "Real-time speech transcription")]
#[command(version)]
struct Args {
    /// Subcommand to control a running Sonori instance
    #[command(subcommand)]
    command: Option<Command>,

    /// Run in CLI mode (no GUI)
    #[arg(
        long,
        help = "Run in CLI mode without GUI, displaying transcription in the terminal"
    )]
    cli: bool,

    /// Transcription mode: realtime or manual
    #[arg(long, value_enum, help = "Set transcription mode")]
    mode: Option<TranscriptionModeArg>,

    /// Start in manual mode (shorthand for --mode manual)
    #[arg(long, help = "Start in manual transcription mode")]
    manual: bool,
}

#[tokio::main(worker_threads = 4)]
async fn main() -> anyhow::Result<()> {
    init_tracing();

    let args = Args::parse();

    // Handle IPC subcommands (control running instance)
    if let Some(Command::Doctor) = args.command {
        return sonori::doctor::run().await;
    }
    if let Some(cmd) = args.command {
        return handle_ipc_command(cmd).await;
    }

    let event_loop = if args.cli {
        None
    } else {
        ipc::replace_running_instance().await;
        let mut event_loop = winit::event_loop::EventLoop::new()?;
        if std::env::var_os("SONORI_CONFIG_PATH").is_none()
            && sonori::config::config_path()
                .is_some_and(|path| matches!(path.try_exists(), Ok(false)))
            && !ui::settings_window::first_run(&mut event_loop)?
        {
            return Ok(());
        }
        Some(event_loop)
    };

    println!("Loading configuration...");
    let (mut app_config, config_path) = read_app_config_with_path();
    match &config_path {
        Some(path) => println!("Configuration loaded from {}", path.display()),
        None => println!("Configuration: using defaults (no config file found)"),
    }
    // Cap OpenMP and OpenBLAS thread pools when unset so prebuilt ONNX Runtime
    // or OpenBLAS libraries do not oversubscribe every logical CPU core.
    let threads = app_config.backend_config.threads.max(1).to_string();
    if std::env::var_os("OMP_NUM_THREADS").is_none() {
        std::env::set_var("OMP_NUM_THREADS", &threads);
    }
    if std::env::var_os("OPENBLAS_NUM_THREADS").is_none() {
        std::env::set_var("OPENBLAS_NUM_THREADS", &threads);
    }
    if app_config.training_data.enabled {
        eprintln!(
            "Warning: training data capture is on. Sonori saves the audio and the text of every dictation in {}.",
            app_config.training_data.dir
        );
    }

    // Set stable portal App ID env var early for consistent identity across launches
    if std::env::var_os("XDG_DESKTOP_PORTAL_APPLICATION_ID").is_none() {
        std::env::set_var(
            "XDG_DESKTOP_PORTAL_APPLICATION_ID",
            sonori::config::APPLICATION_ID,
        );
    }

    // Ensure `dev.sonori.desktop` exists in a host XDG applications directory so
    // `xdg-desktop-portal` can resolve the AppID when running from an AppImage or tarball.
    ensure_portal_desktop_entry();

    // Register with the portal system for persistent permissions
    // This is critical for GlobalShortcuts and other portals to recognize the app across launches
    let app_id =
        AppID::try_from(sonori::config::APPLICATION_ID).expect("Invalid application ID constant");
    // A portal service that hangs on D-Bus activation would block startup for 2 minutes.
    match tokio::time::timeout(Duration::from_secs(5), register_host_app(app_id)).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            eprintln!("Warning: Failed to register host app with portals: {}", e);
            eprintln!(
                "GlobalShortcuts requires {}.desktop in ~/.local/share/applications/ (or a system XDG applications dir). You can also bind `sonori toggle` directly in your compositor config.",
                sonori::config::APPLICATION_ID
            );
        }
        Err(_) => {
            eprintln!("Warning: the XDG portal did not answer within 5 s; continuing without it.")
        }
    }

    // Override transcription mode from CLI arguments
    let transcription_mode = if args.manual {
        TranscriptionMode::Manual
    } else if let Some(mode_arg) = args.mode {
        match mode_arg {
            TranscriptionModeArg::Manual => TranscriptionMode::Manual,
            TranscriptionModeArg::Realtime => TranscriptionMode::RealTime,
        }
    } else {
        TranscriptionMode::from(app_config.general_config.transcription_mode.as_str())
    };

    // Update config with CLI override
    app_config.general_config.transcription_mode = match transcription_mode {
        TranscriptionMode::Manual => "manual".to_string(),
        TranscriptionMode::RealTime => "realtime".to_string(),
    };

    println!("Transcription mode: {:?}", transcription_mode);

    println!("Initializing models...");
    let silero_path = speechcore::download::model_cache_dir()?.join("silero_vad.onnx");
    if !silero_path.metadata().is_ok_and(|meta| meta.len() > 10_000) {
        let part_path = silero_path.with_extension("onnx.part");
        std::fs::write(&part_path, BUNDLED_SILERO_VAD)?;
        std::fs::rename(&part_path, &silero_path)?;
    }
    // The GUI resolves the model in the background, so the overlay shows the
    // download progress and any error. The CLI has no overlay and waits here.
    let transcription_model_path = if args.cli {
        let quant = speechcore::effective_quantization(
            app_config.backend_config.backend,
            &app_config.general_config.model,
            app_config.backend_config.quantization_level,
            app_config.backend_config.gpu_enabled,
        );
        let path = speechcore::resolve_model_path(
            &app_config.general_config.model,
            app_config.backend_config.backend,
            &quant,
        )
        .await?;
        println!("Transcription model ready at: {:?}", path);
        Some(path)
    } else {
        None
    };

    // Initialize sound player
    let sound_player = match SoundPlayer::new(&app_config.sound_config) {
        Ok(player) => {
            println!("Sound player initialized successfully");
            Some(player)
        }
        Err(e) => {
            eprintln!("Failed to initialize sound player: {}", e);
            None
        }
    };

    let menu = ui::SharedMenuControl::default();
    let feedback_sink: Arc<dyn FeedbackSink> = Arc::new(Feedback {
        sound: sound_player,
        waker: menu.waker().clone(),
    });
    let magic_mode_enabled = Arc::new(AtomicBool::new(
        sonori::enhancement::COMPILED
            && app_config.enhancement_config.enabled
            && app_config.enhancement_config.active,
    ));
    let magic_mode_enhancer =
        if sonori::enhancement::COMPILED && app_config.enhancement_config.enabled {
            Some(Arc::new(sonori::enhancement::MagicModeEnhancer::new(
                &app_config,
                magic_mode_enabled.clone(),
            )))
        } else {
            None
        };

    let speech_config: SpeechConfig = app_config.clone().into();
    let mut transcriber =
        RealTimeTranscriber::new(transcription_model_path, speech_config, Some(feedback_sink))?;
    if let Some(problem) = sonori::config::config_file_problem() {
        transcriber
            .get_backend_status()
            .write()
            .report_error(problem);
    }

    transcriber.start()?;

    // Only auto-start recording in real-time mode
    // In manual mode, user explicitly starts/stops sessions
    if matches!(transcription_mode, TranscriptionMode::RealTime) {
        println!("Starting real-time transcription automatically...");
        transcriber.toggle_recording();
    } else {
        println!("Manual mode - ready to start recording on demand");
    }

    if let Some(event_loop) = event_loop {
        run_gui_mode(
            event_loop,
            transcriber,
            app_config,
            magic_mode_enabled,
            magic_mode_enhancer,
            menu,
        )
        .await?;
    } else {
        run_cli_mode(transcriber, transcription_mode).await?;
    }

    Ok(())
}

async fn run_cli_mode(
    transcriber: RealTimeTranscriber,
    mode: TranscriptionMode,
) -> anyhow::Result<()> {
    match mode {
        TranscriptionMode::RealTime => run_realtime_cli(transcriber).await,
        TranscriptionMode::Manual => run_manual_cli(transcriber).await,
    }
}

async fn run_realtime_cli(mut transcriber: RealTimeTranscriber) -> anyhow::Result<()> {
    println!("Running in real-time CLI mode. Press Ctrl+C to exit.");
    println!("Transcription will appear below:");
    println!("=====================================");

    let mut transcript_rx = transcriber.get_transcript_rx();
    let running = transcriber.get_running();

    // Set up Ctrl+C handler
    let running_clone = running.clone();
    tokio::spawn(async move {
        tokio::signal::ctrl_c()
            .await
            .expect("Failed to listen for Ctrl+C");
        println!("\nShutting down...");
        running_clone.store(false, Ordering::Relaxed);
    });

    // Listen for transcriptions and print them
    let mut current_line = String::new();

    loop {
        tokio::select! {
            Ok(message) = transcript_rx.recv() => {
                if !message.is_final {
                    continue; // CLI prints committed text only
                }
                // Clear the current line and print the new transcription
                print!("\r{:100}\r", ""); // Clear line with spaces
                current_line.push(' ');
                current_line.push_str(&message.text);
                print!("{}", current_line);
                std::io::Write::flush(&mut std::io::stdout()).unwrap();
            }
            _ = tokio::time::sleep(tokio::time::Duration::from_millis(100)) => {
                if !running.load(Ordering::Relaxed) {
                    break;
                }
            }
        }
    }

    transcriber.shutdown().await?;
    Ok(())
}

async fn run_manual_cli(mut transcriber: RealTimeTranscriber) -> anyhow::Result<()> {
    println!("Running in manual CLI mode. Controls:");
    println!("  SPACE - Start/Stop recording session");
    println!("  c     - Copy current transcript");
    println!("  r     - Reset transcript");
    println!("  q     - Quit");
    println!("====================================");

    let mut transcript_rx = transcriber.get_transcript_rx();
    let running = transcriber.get_running();
    // Get transcription mode to determine configuration behavior
    let _transcription_mode = transcriber.get_transcription_mode();

    // Set up Ctrl+C handler
    let running_clone = running.clone();
    tokio::spawn(async move {
        tokio::signal::ctrl_c()
            .await
            .expect("Failed to listen for Ctrl+C");
        println!("\nShutting down...");
        running_clone.store(false, Ordering::Relaxed);
    });

    // Set up keyboard input handling with blocking thread
    let (input_tx, mut input_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let running_for_input = running.clone();

    // Spawn blocking task for stdin reading
    std::thread::spawn(move || {
        use std::io::{self, BufRead};
        let stdin = io::stdin();

        loop {
            if !running_for_input.load(Ordering::Relaxed) {
                break;
            }

            let mut line = String::new();
            match stdin.lock().read_line(&mut line) {
                Ok(_) => {
                    let _ = input_tx.send(line.trim().to_lowercase());
                }
                Err(_) => break,
            }
        }
    });

    // Status display
    let mut current_transcript = String::new();
    let mut session_status = "Ready";

    println!(
        "\nStatus: {} | Transcript: {}",
        session_status, current_transcript
    );

    // Main event loop
    loop {
        tokio::select! {
            Ok(message) = transcript_rx.recv() => {
                if !message.is_final {
                    continue; // CLI prints committed text only
                }
                current_transcript.push(' ');
                current_transcript.push_str(&message.text);

                // Clear previous line and print updated status
                print!("\r{:100}\r", ""); // Clear line
                print!("Status: {} | Transcript: {}", session_status, current_transcript);
                std::io::Write::flush(&mut std::io::stdout()).unwrap();
            }
            Some(input) = input_rx.recv() => {
                match input.as_str() {
                    " " | "space" => {
                        println!("\nSpace pressed - toggling session...");
                        // Toggle manual session based on current state
                        let is_currently_recording = transcriber.get_recording().load(std::sync::atomic::Ordering::Relaxed);

                        if is_currently_recording {
                            // Currently recording, stop the session
                            match transcriber.stop_manual_session().await {
                                Ok(()) => {
                                    session_status = "Processing";
                                    println!("Manual session stopped and processing...");
                                }
                                Err(e) => {
                                    eprintln!("Failed to stop manual session: {}", e);
                                }
                            }
                        } else {
                            // Not recording, start a new session
                            match transcriber.start_manual_session().await {
                                Ok(session_id) => {
                                    session_status = "Recording";
                                    println!("Started new manual session: {}", session_id);
                                }
                                Err(e) => {
                                    eprintln!("Failed to start manual session: {}", e);
                                }
                            }
                        }
                    }
                    "c" => {
                        println!("\nCopy transcript requested");
                        let transcript = transcriber.get_transcript();
                        if !transcript.is_empty() {
                            match copy::WlCopy::copy_to_clipboard(&transcript) {
                                Ok(()) => {
                                    println!("Transcript copied to clipboard successfully");
                                }
                                Err(e) => {
                                    eprintln!("Failed to copy transcript: {}", e);
                                }
                            }
                        } else {
                            println!("No transcript to copy (transcript is empty)");
                        }
                    }
                    "r" => {
                        println!("\nReset transcript requested");
                        // Clear the transcript history
                        let transcript_history = transcriber.get_transcript_history();
                        let mut history = transcript_history.write();
                        history.clear();
                        drop(history);

                        // Clear the local current_transcript display
                        current_transcript.clear();

                        // Clear audio visualization data transcript
                        let audio_data = transcriber.get_audio_visualization_data();
                        let mut audio_data_lock = audio_data.write();
                        audio_data_lock.transcript.clear();
                        audio_data_lock.reset_requested = true;
                        drop(audio_data_lock);

                        println!("Transcript reset successfully");
                    }
                    "q" | "quit" => {
                        println!("\nQuit requested");
                        running.store(false, Ordering::Relaxed);
                        break;
                    }
                    _ => {
                        if !input.is_empty() {
                            println!("\nUnknown command: '{}'. Use SPACE, c, r, or q.", input);
                        }
                    }
                }
                // Reprint status after command
                print!("Status: {} | Transcript: {}", session_status, current_transcript);
                std::io::Write::flush(&mut std::io::stdout()).unwrap();
            }
            _ = tokio::time::sleep(tokio::time::Duration::from_millis(500)) => {
                if !running.load(Ordering::Relaxed) {
                    break;
                }

                // Update session status based on manual session state
                if let Some(manual_status) = transcriber.get_manual_session_status() {
                    session_status = if manual_status.is_recording {
                        "Recording"
                    } else if manual_status.is_processing {
                        "Processing"
                    } else {
                        "Session Active"
                    };
                } else {
                    session_status = "Ready";
                }
            }
        }
    }

    transcriber.shutdown().await?;
    Ok(())
}

/// Longest transcript the overlay keeps. A long realtime session would otherwise
/// grow it, and the copy of it on every final, without bound.
const MAX_OVERLAY_TRANSCRIPT_BYTES: usize = 20_000;

/// Plays the sound cues, and wakes the UI when a session starts, so the
/// cursor ring shows at once.
struct Feedback {
    sound: Option<Arc<SoundPlayer>>,
    waker: ui::UiWaker,
}

impl FeedbackSink for Feedback {
    fn play(&self, event: FeedbackEvent) {
        // Cursor mode runs only in manual mode, so only a session start shows it.
        if event == FeedbackEvent::SessionStart {
            self.waker.wake();
        }
        if let Some(sound) = &self.sound {
            FeedbackSink::play(sound.as_ref(), event);
        }
    }
}

/// A finished transcript and what to do with it.
struct Output {
    text: String,
    mode: OutputMode,
    /// Saved after the delivery, when training data capture is on.
    capture: Option<Box<sonori::training_data::Capture>>,
}

async fn run_gui_mode(
    event_loop: winit::event_loop::EventLoop,
    transcriber: RealTimeTranscriber,
    app_config: AppConfig,
    magic_mode_enabled: Arc<AtomicBool>,
    magic_mode_enhancer: Option<Arc<sonori::enhancement::MagicModeEnhancer>>,
    menu: ui::SharedMenuControl,
) -> anyhow::Result<()> {
    let transcript_history = transcriber.get_transcript_history();
    let transcript_rx = transcriber.get_transcript_rx();
    let audio_visualization_data = transcriber.get_audio_visualization_data();
    let backend_status = transcriber.get_backend_status();
    if let Some(enhancer) = &magic_mode_enhancer {
        if magic_mode_enabled.load(Ordering::Acquire) {
            refresh_magic_mode(enhancer, &magic_mode_enabled, &backend_status);
        }
    }
    let last_transcript = Arc::new(parking_lot::RwLock::new(LastTranscript::default()));

    // Settings changes reach the pipeline through this channel, so they apply
    // without a restart.
    let (config_tx, config_rx) = tokio::sync::watch::channel(app_config.clone());

    let (final_tx, final_rx) = tokio::sync::mpsc::unbounded_channel::<FinalTranscript>();
    // Single bounded queue for clipboard/paste work.
    let (output_tx, output_rx) = tokio::sync::mpsc::channel::<Output>(128);

    let delivery = ui::SharedDelivery::default();
    tokio::spawn(consume_transcripts(
        transcript_rx,
        final_tx,
        transcript_history.clone(),
        audio_visualization_data.clone(),
        delivery.clone(),
    ));
    tokio::spawn(finalize_transcripts(
        final_rx,
        magic_mode_enhancer.clone(),
        transcript_history,
        audio_visualization_data.clone(),
        last_transcript.clone(),
        backend_status.clone(),
        config_rx.clone(),
        output_tx.clone(),
    ));
    tokio::spawn(output_worker(
        output_rx,
        app_config.portal_config.enable_xdg_portal,
        config_rx.clone(),
        backend_status.clone(),
        delivery.clone(),
    ));

    let (app_tx, app_rx) = tokio::sync::mpsc::unbounded_channel::<AppCommand>();
    tokio::spawn(handle_app_commands(
        app_rx,
        last_transcript,
        output_tx,
        magic_mode_enabled.clone(),
        magic_mode_enhancer.clone(),
        config_tx.clone(),
        backend_status.clone(),
    ));

    // Settings and `sonori language` apply runtime config changes without a restart.
    {
        let language = transcriber.get_language();
        let mut config_rx = config_rx;
        let enhancer = magic_mode_enhancer.clone();
        let active = magic_mode_enabled.clone();
        let status = backend_status.clone();
        let mut last_magic_gpu = app_config.enhancement_config.gpu_enabled;
        tokio::spawn(async move {
            while config_rx.changed().await.is_ok() {
                let (new_language, new_magic_gpu) = {
                    let cfg = config_rx.borrow();
                    (
                        cfg.general_config.language.clone(),
                        cfg.enhancement_config.gpu_enabled,
                    )
                };
                if *language.read() != new_language {
                    println!("Transcription language set to {}", new_language);
                    *language.write() = new_language;
                }
                if new_magic_gpu != last_magic_gpu {
                    last_magic_gpu = new_magic_gpu;
                    if let Some(enhancer) = enhancer.clone() {
                        let active = active.clone();
                        let status = status.clone();
                        tokio::task::spawn_blocking(move || {
                            if let Err(error) = enhancer.set_gpu_enabled(new_magic_gpu) {
                                active.store(false, Ordering::Release);
                                eprintln!("Magic Mode reload failed: {error}");
                                status
                                    .write()
                                    .report_error(format!("Magic Mode reload failed: {error}"));
                            }
                        });
                    }
                }
            }
        });
    }

    let running = transcriber.get_running();
    let recording = transcriber.get_recording();
    let manual_session_sender = transcriber.get_manual_session_sender();

    // SIGTERM and Ctrl+C shut down cleanly: the event loop sees the running flag
    // within one idle poll. A second signal exits at once, in case shutdown hangs.
    {
        let running = running.clone();
        tokio::spawn(async move {
            use tokio::signal::unix::{signal, SignalKind};
            let (Ok(mut term), Ok(mut int)) = (
                signal(SignalKind::terminate()),
                signal(SignalKind::interrupt()),
            ) else {
                eprintln!("Failed to install signal handlers");
                return;
            };
            tokio::select! {
                _ = term.recv() => {}
                _ = int.recv() => {}
            }
            println!("Shutdown signal received");
            running.store(false, Ordering::Relaxed);
            tokio::select! {
                _ = term.recv() => {}
                _ = int.recv() => {}
            }
            std::process::exit(130);
        });
    }
    let transcription_mode_ref = transcriber.get_transcription_mode_ref();
    let backend_command_tx = transcriber.backend_command_sender();

    // System tray: start if enabled in configuration
    let tray_command_rx = if app_config.window_behavior_config.show_in_system_tray {
        match system_tray::run_system_tray(
            recording.clone(),
            transcription_mode_ref.clone(),
            running.clone(),
        )
        .await
        {
            Ok(command_rx) => {
                println!("System tray initialized successfully");
                Some(command_rx)
            }
            Err(e) => {
                eprintln!("Failed to initialize system tray: {}", e);
                None
            }
        }
    } else {
        None
    };

    // Global shortcuts: register Super+\ (or configured) to toggle manual session
    let hotkey_state: SharedHotkeyState = Arc::new(parking_lot::RwLock::new(HotkeyState::Disabled));
    if app_config.portal_config.enable_global_shortcuts {
        let accelerator = app_config.portal_config.manual_toggle_accelerator.clone();
        let shortcut_mode = app_config.portal_config.shortcut_mode;
        let manual_tx = manual_session_sender.clone();
        let app_tx = app_tx.clone();
        let mode_ref = transcription_mode_ref.clone();
        let running_ref = running.clone();
        let hotkey_state = hotkey_state.clone();
        let menu = menu.clone();
        let recording = recording.clone();
        tokio::spawn(async move {
            if let Err(e) = crate::global_shortcuts::run_listener(
                &accelerator,
                shortcut_mode,
                manual_tx,
                app_tx,
                mode_ref,
                running_ref,
                hotkey_state,
                menu,
                recording,
            )
            .await
            {
                eprintln!("Global shortcuts failed: {:#}", e);
            }
        });
    }

    // IPC server: enable external control via CLI (for niri/sway keybindings)
    {
        let ipc_server = ipc::IpcServer::new(
            magic_mode_enhancer,
            manual_session_sender.clone(),
            app_tx.clone(),
            transcription_mode_ref.clone(),
            recording.clone(),
            running.clone(),
            backend_status.clone(),
            hotkey_state.clone(),
            menu.clone(),
        );
        tokio::spawn(async move {
            if let Err(e) = ipc_server.run().await {
                eprintln!("IPC server error: {}", e);
            }
        });
    }

    // Run the UI with AtomicBool values directly and pass the configuration
    ui::run_with_audio_data(
        event_loop,
        ui::UiHandles {
            audio_data: audio_visualization_data,
            running,
            recording,
            magic_mode_enabled,
            config: app_config,
            manual_session_sender: Some(manual_session_sender),
            transcription_mode_ref,
            tray_command_rx,
            backend_status: Some(backend_status),
            backend_command_tx,
            config_tx,
            app_tx,
            hotkey_state,
            delivery,
            menu,
        },
    );

    // UI has exited, perform cleanup
    let mut transcriber = transcriber;
    transcriber.shutdown().await?;

    Ok(())
}

/// Shows interim hypotheses and hands finals on. It never waits on slow work,
/// so the broadcast channel cannot lag and drop final transcripts.
async fn consume_transcripts(
    mut transcript_rx: tokio::sync::broadcast::Receiver<speechcore::TranscriptionMessage>,
    final_tx: tokio::sync::mpsc::UnboundedSender<FinalTranscript>,
    transcript_history: Arc<parking_lot::RwLock<String>>,
    audio_visualization_data: Arc<parking_lot::RwLock<speechcore::AudioVisualizationData>>,
    delivery: ui::SharedDelivery,
) {
    loop {
        let message = match transcript_rx.recv().await {
            Ok(message) => message,
            Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                eprintln!("Transcript consumer lagged; skipped {} message(s)", skipped);
                continue;
            }
            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
        };

        // Speechcore already drops transcripts of cancelled sessions. A finished
        // session's text still arrives after the next session started, and is kept.

        // Interim streaming hypotheses: show as a live preview only — no
        // history append, enhancement, file save, or clipboard paste. The
        // final message for this utterance commits and supersedes it.
        if !message.is_final {
            let preview = {
                let live = format!("{} {}", message.text, message.tentative);
                let history = transcript_history.read();
                format!("{} {}", history, live.trim()).trim().to_string()
            };
            // Trailing ellipsis marks the live, provisional tail; the final
            // message replaces it with committed text (no marker).
            audio_visualization_data.write().transcript = format!("{preview} …");
            delivery.write().set_live(message.text, message.tentative);
            continue;
        }

        delivery.write().received += 1;
        let final_transcript = FinalTranscript {
            text: message.text,
            session_id: message.session_id,
            record: message.record,
        };
        if final_tx.send(final_transcript).is_err() {
            break;
        }
    }
}

struct FinalTranscript {
    text: String,
    session_id: Option<String>,
    record: Option<Arc<speechcore::SessionRecord>>,
}

#[derive(Default)]
struct LastTranscript {
    original: String,
    enhanced: Option<String>,
}

/// Runs Magic Mode, then commits each final transcript in arrival order.
async fn finalize_transcripts(
    mut final_rx: tokio::sync::mpsc::UnboundedReceiver<FinalTranscript>,
    magic_mode_enhancer: Option<Arc<sonori::enhancement::MagicModeEnhancer>>,
    transcript_history: Arc<parking_lot::RwLock<String>>,
    audio_visualization_data: Arc<parking_lot::RwLock<speechcore::AudioVisualizationData>>,
    last_transcript: Arc<parking_lot::RwLock<LastTranscript>>,
    status: Arc<parking_lot::RwLock<speechcore::BackendStatus>>,
    config_rx: tokio::sync::watch::Receiver<AppConfig>,
    output_tx: tokio::sync::mpsc::Sender<Output>,
) {
    // Session of the last pasted segment. Real-time segments share one session,
    // and so do the parts of a long manual recording. Each new manual recording
    // gets its own, and may go to another text field.
    let mut last_session: Option<Option<String>> = None;

    while let Some(FinalTranscript {
        text: mut transcription,
        session_id,
        record,
    }) = final_rx.recv().await
    {
        let processed = transcription.clone();
        if let Some(enhancer) = &magic_mode_enhancer {
            if let Err(error) = enhancer.enhance(&mut transcription).await {
                eprintln!("Magic Mode kept original: {error}");
                status
                    .write()
                    .report_error(format!("Magic Mode kept original: {error}"));
            }
        }

        let updated_transcript = {
            let mut history = transcript_history.write();
            if !history.is_empty() {
                history.push(' ');
            }
            history.push_str(&transcription);
            trim_front(&mut history, MAX_OVERLAY_TRANSCRIPT_BYTES);
            history.clone()
        };
        audio_visualization_data.write().transcript = updated_transcript;
        *last_transcript.write() = LastTranscript {
            original: processed.clone(),
            enhanced: (transcription != processed).then(|| transcription.clone()),
        };

        let (history_enabled, history_path, output_mode, capture) = {
            let config = config_rx.borrow();
            let capture = record
                .filter(|_| config.training_data.enabled)
                .map(|record| sonori::training_data::Capture {
                    record,
                    session_id: session_id.clone(),
                    magic_text: (transcription != processed).then(|| transcription.clone()),
                    text: processed,
                    app_id: None,
                    model: config.general_config.model.clone(),
                    gpu: config.backend_config.gpu_enabled,
                    vad_sensitivity: format!("{:?}", config.vad_config.sensitivity),
                    output_mode: format!("{:?}", config.portal_config.output_mode),
                });
            (
                config.history_config.enabled,
                config.history_config.path.clone(),
                config.portal_config.output_mode,
                capture,
            )
        };
        let capture = match capture {
            Some(mut capture) => {
                // Where the text goes; asked before the paste moves anything.
                capture.app_id = tokio::task::spawn_blocking(sonori::copy::focused_app_id)
                    .await
                    .ok()
                    .flatten();
                Some(Box::new(capture))
            }
            None => None,
        };
        if let Err(e) = sonori::transcript_writer::append_to_transcript_history(
            &transcription,
            &history_path,
            history_enabled,
        ) {
            eprintln!("Failed to save transcript history: {}", e);
        }

        // A segment that continues the last pasted session needs a space.
        let segment_with_space = if last_session.as_ref() == Some(&session_id) {
            format!(" {}", transcription)
        } else {
            transcription
        };
        last_session = Some(session_id);
        let output = Output {
            text: segment_with_space,
            mode: output_mode,
            capture,
        };
        if output_tx.send(output).await.is_err() {
            eprintln!("Output worker stopped before transcript delivery");
            break;
        }
    }
}

/// Drops whole words from the front until `text` fits in `max_bytes`.
fn trim_front(text: &mut String, max_bytes: usize) {
    if text.len() <= max_bytes {
        return;
    }
    let mut cut = text.len() - max_bytes;
    while !text.is_char_boundary(cut) {
        cut += 1;
    }
    let cut = text[cut..]
        .find(char::is_whitespace)
        .map_or(cut, |space| cut + space + 1);
    text.drain(..cut);
}

/// Delivers transcripts: clipboard and paste shortcut (through the portal when it
/// is enabled, else or on failure through wtype/dotool), typing, or clipboard only.
async fn output_worker(
    mut output_rx: tokio::sync::mpsc::Receiver<Output>,
    enable_portal: bool,
    config_rx: tokio::sync::watch::Receiver<AppConfig>,
    status: Arc<parking_lot::RwLock<speechcore::BackendStatus>>,
    delivery: ui::SharedDelivery,
) {
    let portal = if enable_portal {
        match portal_input::PortalInput::new().await {
            Ok(p) => Some(p),
            Err(e) => {
                eprintln!(
                    "Portal integration disabled: {}. Falling back to wtype/dotool.",
                    e
                );
                None
            }
        }
    } else {
        None
    };

    while let Some(Output {
        text,
        mode,
        capture,
    }) = output_rx.recv().await
    {
        let paste_shortcut = config_rx.borrow().portal_config.paste_shortcut.clone();
        let shown = text.trim().to_string();
        let (outcome, restore) = deliver(text, mode, portal.as_ref(), paste_shortcut).await;
        if let ui::DeliveryOutcome::Failed(message) = &outcome {
            status.write().report_error(message.clone());
        }
        if let Some(capture) = capture {
            let dir = config_rx.borrow().training_data.dir.clone();
            let outcome = outcome.clone();
            tokio::task::spawn_blocking(move || {
                if let Err(e) = sonori::training_data::save(&dir, &capture, &outcome) {
                    eprintln!("Failed to save training data: {e}");
                }
            });
        }
        delivery.write().record(shown, outcome);
        // Before the next transcript, so its save sees the user's content.
        if let Some(offer) = restore {
            let _ = tokio::task::spawn_blocking(move || offer.restore()).await;
        }
    }
}

/// How long an app may take to read the clipboard after the paste keys.
const PASTE_WAIT: Duration = Duration::from_secs(1);

/// Puts one transcript where `mode` says and reports how that went. After a
/// paste that an app took, the returned offer restores the old clipboard.
async fn deliver(
    text: String,
    mode: OutputMode,
    portal: Option<&portal_input::PortalInput>,
    paste_shortcut: String,
) -> (ui::DeliveryOutcome, Option<paste_check::Offer>) {
    let mut restore = None;
    let outcome = deliver_inner(text, mode, portal, paste_shortcut, &mut restore).await;
    (outcome, restore)
}

async fn deliver_inner(
    text: String,
    mode: OutputMode,
    portal: Option<&portal_input::PortalInput>,
    paste_shortcut: String,
    restore: &mut Option<paste_check::Offer>,
) -> ui::DeliveryOutcome {
    use ui::DeliveryOutcome::{Copied, Failed, Pasted, Typed};
    // Asks the compositor for the focused app, so it runs only when a paste needs it.
    let with_shift = |setting: String| async move {
        tokio::task::spawn_blocking(move || copy::paste_with_shift(&setting))
            .await
            .unwrap_or(true)
    };
    let label = |with_shift: bool| if with_shift { "Ctrl+Shift+V" } else { "Ctrl+V" };

    if mode == OutputMode::Type {
        let typed_text = text.clone();
        // The input method inserts at once; key events are the fallback.
        let typed = tokio::task::spawn_blocking(move || match input_method::insert(&typed_text) {
            Ok(()) => {
                println!("Type: inserted through the input method");
                Ok(())
            }
            Err(input_method::Error::Unusable(e)) => {
                println!("Type: input method unusable ({e}); typing keys");
                copy::type_text(&typed_text)
            }
            Err(input_method::Error::Partial(e)) => {
                Err(format!("the input method stopped part way ({e})"))
            }
        })
        .await
        .unwrap_or_else(|e| Err(e.to_string()));
        let Err(e) = typed else {
            return Typed;
        };
        eprintln!("Typing failed: {}", e);
        // Fall through to the clipboard, so the text is not lost.
        return Failed(match copy_to_clipboard(text).await {
            Ok(()) => {
                let keys = label(with_shift(paste_shortcut).await);
                format!("Typing failed; copied — press {keys}")
            }
            Err(e) => format!("Typing and clipboard copy failed: {e}"),
        });
    }

    if mode == OutputMode::Clipboard {
        return match copy_to_clipboard(text).await {
            Ok(()) => Copied,
            Err(e) => {
                eprintln!("Clipboard copy failed: {}", e);
                Failed(format!("Clipboard copy failed: {e}"))
            }
        };
    }

    // Sonori serves the clipboard during the paste, so it sees if an app took the
    // text, and it saves the old content for the restore.
    let offer_text = text.clone();
    let offer = tokio::task::spawn_blocking(move || paste_check::Offer::set(&offer_text))
        .await
        .unwrap_or_else(|e| Err(e.to_string()));
    if let Err(e) = &offer {
        eprintln!("Paste check unavailable: {e}");
        if let Err(e) = copy_to_clipboard(text.clone()).await {
            eprintln!("Clipboard copy failed: {}", e);
            return Failed(format!("Clipboard copy failed: {e}"));
        }
    }

    // The query also gives clipboard managers a moment before the paste keys.
    let (with_shift, ()) = tokio::join!(
        with_shift(paste_shortcut),
        tokio::time::sleep(Duration::from_millis(50))
    );

    let injected = std::time::Instant::now();
    let mut pasted = Err("no paste method".to_string());
    if let Some(portal) = portal {
        pasted = portal.paste(with_shift).await.map_err(|e| e.to_string());
        if let Err(e) = &pasted {
            eprintln!("Portal paste failed: {}; trying wtype/dotool", e);
        }
    }
    if pasted.is_err() {
        pasted = tokio::task::spawn_blocking(move || copy::paste_via_keystroke(with_shift))
            .await
            .unwrap_or_else(|e| Err(e.to_string()));
    }

    let taken = match offer {
        Ok(offer) => tokio::task::spawn_blocking(move || {
            let taken = offer.read_since(injected, PASTE_WAIT);
            (taken, offer)
        })
        .await
        .ok()
        .and_then(|(taken, offer)| {
            if taken == Some(true) {
                *restore = Some(offer);
            }
            taken
        }),
        Err(_) => None,
    };
    match (pasted, taken) {
        (Err(e), _) => {
            eprintln!("Paste failed: {}", e);
            Failed(format!(
                "Copied, paste failed — press {}",
                label(with_shift)
            ))
        }
        (Ok(()), Some(false)) => {
            println!("Paste check: no app read the text");
            Failed("Not pasted — it is in the clipboard".to_string())
        }
        (Ok(()), Some(true)) => Pasted,
        (Ok(()), None) => ui::DeliveryOutcome::Unverified,
    }
}

async fn copy_to_clipboard(text: String) -> Result<(), String> {
    tokio::task::spawn_blocking(move || copy::WlCopy::copy_to_clipboard(&text))
        .await
        .unwrap_or_else(|e| Err(e.to_string()))
}

fn refresh_magic_mode(
    enhancer: &Arc<sonori::enhancement::MagicModeEnhancer>,
    active: &Arc<AtomicBool>,
    status: &Arc<parking_lot::RwLock<speechcore::BackendStatus>>,
) {
    let enhancer = enhancer.clone();
    let active = active.clone();
    let status = status.clone();
    tokio::task::spawn_blocking(move || {
        if let Err(error) = enhancer.refresh() {
            active.store(false, Ordering::Release);
            eprintln!("Magic Mode unavailable: {error}");
            status
                .write()
                .report_error(format!("Magic Mode unavailable: {error}"));
        }
    });
}

async fn handle_app_commands(
    mut app_rx: tokio::sync::mpsc::UnboundedReceiver<AppCommand>,
    last_transcript: Arc<parking_lot::RwLock<LastTranscript>>,
    output_tx: tokio::sync::mpsc::Sender<Output>,
    magic_mode_enabled: Arc<AtomicBool>,
    magic_mode_enhancer: Option<Arc<sonori::enhancement::MagicModeEnhancer>>,
    config_tx: tokio::sync::watch::Sender<AppConfig>,
    status: Arc<parking_lot::RwLock<speechcore::BackendStatus>>,
) {
    while let Some(command) = app_rx.recv().await {
        match command {
            AppCommand::CopyLast | AppCommand::CopyOriginal | AppCommand::PasteLast => {
                let text = {
                    let last = last_transcript.read();
                    if matches!(command, AppCommand::CopyOriginal) {
                        last.original.clone()
                    } else {
                        last.enhanced.as_ref().unwrap_or(&last.original).clone()
                    }
                };
                if text.is_empty() {
                    status.write().report_error("No transcript yet");
                    continue;
                }
                let mode = if matches!(command, AppCommand::CopyLast | AppCommand::CopyOriginal) {
                    OutputMode::Clipboard
                } else {
                    OutputMode::Paste
                };
                if output_tx
                    .try_send(Output {
                        text,
                        mode,
                        capture: None,
                    })
                    .is_err()
                {
                    status.write().report_error("Paste queue full; try again");
                }
            }
            AppCommand::Deliver(text) => {
                let mode = config_tx.borrow().portal_config.output_mode;
                if output_tx
                    .try_send(Output {
                        text,
                        mode,
                        capture: None,
                    })
                    .is_err()
                {
                    status.write().report_error("Paste queue full; try again");
                }
            }
            AppCommand::ToggleMagicMode => {
                if !sonori::enhancement::COMPILED {
                    status
                        .write()
                        .report_error("Magic Mode is not included in this build");
                    continue;
                }
                let Some(enhancer) = magic_mode_enhancer.as_ref() else {
                    status
                        .write()
                        .report_error("Magic Mode is off: set enhancement_config.enabled");
                    continue;
                };
                let active = !magic_mode_enabled.load(Ordering::Relaxed);
                if active && config_tx.borrow().enhancement_config.model().is_none() {
                    status
                        .write()
                        .report_error("Set enhancement_config.model in config.toml and restart");
                    continue;
                }
                magic_mode_enabled.store(active, Ordering::Release);
                println!("Magic Mode {}", if active { "on" } else { "off" });
                refresh_magic_mode(enhancer, &magic_mode_enabled, &status);
                persist_config(&config_tx, &status, |config| {
                    config.enhancement_config.active = active
                });
            }
            AppCommand::SetLanguage(code) => {
                persist_config(&config_tx, &status, |config| {
                    config.general_config.language = code.clone()
                });
            }
        }
    }
}

/// Applies `change` to the running config and the config file.
fn persist_config(
    config_tx: &tokio::sync::watch::Sender<AppConfig>,
    status: &parking_lot::RwLock<speechcore::BackendStatus>,
    change: impl Fn(&mut AppConfig),
) {
    config_tx.send_modify(&change);
    let (mut config, _) = read_app_config_with_path();
    change(&mut config);
    if let Err(e) = sonori::config::write_app_config(&config) {
        eprintln!("Failed to save config: {}", e);
        status
            .write()
            .report_error(format!("Setting not saved: {e}"));
    }
}

fn init_tracing() {
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("speechcore=info"));
    let _ = tracing_subscriber::fmt().with_env_filter(filter).try_init();
}

/// Handle IPC subcommands by sending them to the running Sonori instance
async fn handle_ipc_command(cmd: Command) -> anyhow::Result<()> {
    let ipc_cmd = match cmd {
        Command::Toggle => IpcCommand::Toggle,
        Command::Start => IpcCommand::Start,
        Command::Stop => IpcCommand::Stop,
        Command::Cancel => IpcCommand::Cancel,
        Command::Status => IpcCommand::Status,
        Command::SwitchMode { mode } => IpcCommand::SwitchMode { mode },
        Command::CopyLast => IpcCommand::CopyLast,
        Command::CopyOriginal => IpcCommand::CopyOriginal,
        Command::PasteLast => IpcCommand::PasteLast,
        Command::Magic => IpcCommand::ToggleMagic,
        Command::Language { code } => IpcCommand::Language { code },
        Command::Menu => IpcCommand::Menu,
        Command::Settings { section } => IpcCommand::Settings { section },
        Command::Doctor => unreachable!("handled before IPC dispatch"),
    };

    match ipc::send_command(ipc_cmd).await {
        Ok(response) => {
            if let Some(status) = response.status {
                // Status command: print JSON
                println!("{}", serde_json::to_string_pretty(&status)?);
            } else if let Some(message) = response.message {
                // Other commands: print message
                if response.success {
                    println!("{}", message);
                } else {
                    eprintln!("Error: {}", message);
                    std::process::exit(1);
                }
            }
            Ok(())
        }
        Err(e) => {
            eprintln!("Error: {}", e);
            std::process::exit(1);
        }
    }
}

/// Ensure `{APPLICATION_ID}.desktop` exists in a host XDG applications directory
/// so `xdg-desktop-portal` can resolve Sonori's AppID when launched from an
/// AppImage, tarball, or local build (fixes GlobalShortcuts on Hyprland).
fn ensure_portal_desktop_entry() {
    use std::path::PathBuf;

    let desktop_name = format!("{}.desktop", sonori::config::APPLICATION_ID);

    // System-installed packages (.deb, .rpm, NixOS) already ship the desktop file.
    // Ignore transient AppImage mount paths (`/tmp/.mount_*`) that the portal daemon cannot see.
    let data_dirs =
        std::env::var("XDG_DATA_DIRS").unwrap_or_else(|_| "/usr/local/share:/usr/share".into());
    for dir in data_dirs.split(':').filter(|d| !d.is_empty()) {
        if dir.starts_with("/tmp/.mount_") {
            continue;
        }
        if PathBuf::from(dir)
            .join("applications")
            .join(&desktop_name)
            .exists()
        {
            return;
        }
    }

    let user_apps_dir = if let Some(xdg_data_home) = std::env::var_os("XDG_DATA_HOME") {
        PathBuf::from(xdg_data_home).join("applications")
    } else if let Some(home) = std::env::var_os("HOME") {
        PathBuf::from(home).join(".local/share/applications")
    } else {
        return;
    };

    let target = user_apps_dir.join(&desktop_name);
    let exec_path = std::env::var_os("APPIMAGE")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::current_exe().ok());
    let Some(exec_path) = exec_path else {
        return;
    };
    let exec_str = exec_path.to_string_lossy();

    // Keep an existing user-local file unless it points to a moved/missing AppImage.
    if target.exists() {
        let stale_appimage = std::env::var_os("APPIMAGE").is_some()
            && std::fs::read_to_string(&target)
                .ok()
                .and_then(|body| {
                    body.lines()
                        .find_map(|l| l.strip_prefix("Exec="))
                        .map(|v| v.trim().trim_matches('"').to_string())
                })
                .is_some_and(|old| old != exec_str && !PathBuf::from(&old).exists());
        if !stale_appimage {
            return;
        }
    }

    if let Err(e) = std::fs::create_dir_all(&user_apps_dir) {
        eprintln!(
            "Warning: could not create {}: {}",
            user_apps_dir.display(),
            e
        );
        return;
    }

    let escaped_exec = exec_str.replace('\\', "\\\\").replace('"', "\\\"");
    let contents = format!(
        "[Desktop Entry]\n\
         Version=1.0\n\
         Type=Application\n\
         Name=Sonori\n\
         GenericName=Local AI Speech Transcription\n\
         Comment=Local AI-powered speech transcription\n\
         Exec=\"{escaped_exec}\"\n\
         Icon=sonori\n\
         Terminal=false\n\
         Categories=AudioVideo;Audio;Utility;Accessibility;\n"
    );

    if let Err(e) = std::fs::write(&target, contents) {
        eprintln!(
            "Warning: could not write {} for portal registration: {}",
            target.display(),
            e
        );
    }
}
