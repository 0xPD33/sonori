use parking_lot::RwLock;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use winit::{
    application::ApplicationHandler,
    cursor::CursorIcon,
    dpi::{LogicalPosition, LogicalSize, PhysicalSize},
    event::{DeviceEvent, DeviceId, ElementState, KeyEvent, Modifiers, MouseButton, WindowEvent},
    event_loop::{ActiveEventLoop, ControlFlow, DeviceEvents, EventLoop},
    keyboard::{KeyCode, PhysicalKey},
    monitor::{MonitorHandle, VideoMode},
    platform::wayland::ActiveEventLoopExtWayland,
    window::{WindowAttributes, WindowId},
};

use winit::platform::wayland::{Anchor, KeyboardInteractivity, Layer, WindowAttributesWayland};

use super::cursor_overlay::{
    CursorOverlay, CursorOverlayHandles, MenuChange, SharedDelivery, SharedMenuControl,
};
use super::settings_window::{surface_size, SettingsHandles, SettingsWindow};
use super::window::WindowState;

// Constants from window.rs
use super::window::MARGIN;
use crate::config::{AppConfig, CustomWindowPosition, DisplayConfig, DisplayMode, WindowPosition};
use crate::hotkey::SharedHotkeyState;
use crate::ipc::AppCommand;
use speechcore::{AudioVisualizationData, BackendStatus};

const DRAG_DEBUG_ENV: &str = "SONORI_DRAG_DEBUG";
pub(super) const DRAG_RAW_MOTION_SCALE: f64 = 1.25;
const DRAG_CATCH_UP_FACTOR: f64 = 0.04;
const DRAG_MAX_CATCH_UP_PX: f64 = 2.0;
const DRAG_MAX_CATCH_UP_TO_RAW_RATIO: f64 = 0.25;
const DRAG_MAX_FRAME_DELTA_PX: f64 = 96.0;
const DRAG_EDGE_INSET_PX: i32 = 32;
/// How often an idle overlay checks shared state for changes to paint.
const IDLE_POLL_INTERVAL: Duration = Duration::from_millis(100);
/// A visible cursor overlay polls faster, to follow the session closely. While it
/// is hidden, a recording start or a menu request wakes the loop at once.
const CURSOR_POLL_INTERVAL: Duration = Duration::from_millis(30);
const ORPHAN_GRACE: Duration = Duration::from_secs(5);

/// Everything the UI shares with the rest of the app.
pub struct UiHandles {
    pub audio_data: Arc<RwLock<AudioVisualizationData>>,
    pub running: Arc<AtomicBool>,
    pub recording: Arc<AtomicBool>,
    pub magic_mode_enabled: Arc<AtomicBool>,
    pub config: AppConfig,
    pub manual_session_sender: Option<tokio::sync::mpsc::Sender<speechcore::ManualSessionCommand>>,
    pub transcription_mode_ref: Arc<AtomicU8>,
    pub tray_command_rx:
        Option<tokio::sync::mpsc::UnboundedReceiver<crate::system_tray::TrayCommand>>,
    pub backend_status: Option<Arc<RwLock<BackendStatus>>>,
    pub backend_command_tx: Option<tokio::sync::mpsc::UnboundedSender<speechcore::BackendCommand>>,
    /// Receives each config the Settings window applies.
    pub config_tx: tokio::sync::watch::Sender<AppConfig>,
    pub app_tx: tokio::sync::mpsc::UnboundedSender<AppCommand>,
    pub hotkey_state: SharedHotkeyState,
    /// Each delivered transcript, for the cursor-mode bubble.
    pub delivery: SharedDelivery,
    /// Opens the cursor-mode menu from IPC (a held hotkey or `sonori menu`).
    pub menu: SharedMenuControl,
}

pub(super) fn settings_attributes(
    event_loop: &dyn ActiveEventLoop,
    position: Option<(f64, f64)>,
) -> WindowAttributes {
    let mut attrs = WindowAttributes::default()
        .with_title("Sonori Settings")
        .with_surface_size(surface_size())
        .with_decorations(false)
        .with_transparent(true)
        .with_resizable(false)
        .with_cursor(CursorIcon::Default);

    if event_loop.is_wayland() {
        // Layer shell, because this winit fork gives other windows no pointer
        // events. Without an anchor the compositor centers the surface;
        // on-demand keyboard focus lets the text fields take typing.
        let mut wayland_attrs = WindowAttributesWayland::default()
            .with_layer_shell()
            .with_layer(Layer::Overlay)
            .with_exclusive_zone(-1)
            .with_keyboard_interactivity(KeyboardInteractivity::OnDemand);
        if let Some((x, y)) = position {
            wayland_attrs = wayland_attrs
                .with_anchor(Anchor::TOP | Anchor::LEFT)
                .with_margin(y.round() as i32, 0, 0, x.round() as i32);
        }
        attrs = attrs.with_platform_attributes(Box::new(wayland_attrs));
    }
    attrs
}

pub fn run_with_audio_data(event_loop: EventLoop, handles: UiHandles) {
    handles.menu.waker().set(event_loop.create_proxy());
    let mut app = WindowApp {
        windows: HashMap::new(),
        audio_data: Some(handles.audio_data),
        running: Some(handles.running),
        recording: Some(handles.recording),
        magic_mode_enabled: Some(handles.magic_mode_enabled),
        current_modifiers: Modifiers::default(),
        config: handles.config,
        manual_session_sender: handles.manual_session_sender,
        transcription_mode_ref: handles.transcription_mode_ref,
        tray_command_rx: handles.tray_command_rx,
        backend_status: handles.backend_status,
        backend_command_tx: handles.backend_command_tx,
        config_tx: handles.config_tx,
        app_tx: handles.app_tx,
        hotkey_state: handles.hotkey_state,
        settings_window: None,
        settings_window_id: None,
        settings_position: None,
        settings_font_system: None,
        window_drag: None,
        orphaned_since: None,
        overlay_created: false,
        delivery: handles.delivery,
        menu: handles.menu,
        cursor_overlay: None,
        gpu: None,
    };

    event_loop
        .run_app(&mut app)
        .expect("Event loop exited with error");
}

pub struct WindowApp {
    pub windows: HashMap<WindowId, WindowState>,
    pub audio_data: Option<Arc<RwLock<AudioVisualizationData>>>,
    pub running: Option<Arc<AtomicBool>>,
    pub recording: Option<Arc<AtomicBool>>,
    pub magic_mode_enabled: Option<Arc<AtomicBool>>,
    pub current_modifiers: Modifiers,
    pub config: AppConfig,
    pub manual_session_sender: Option<tokio::sync::mpsc::Sender<speechcore::ManualSessionCommand>>,
    pub transcription_mode_ref: Arc<AtomicU8>,
    pub tray_command_rx:
        Option<tokio::sync::mpsc::UnboundedReceiver<crate::system_tray::TrayCommand>>,
    pub backend_status: Option<Arc<RwLock<BackendStatus>>>,
    pub backend_command_tx: Option<tokio::sync::mpsc::UnboundedSender<speechcore::BackendCommand>>,
    config_tx: tokio::sync::watch::Sender<AppConfig>,
    app_tx: tokio::sync::mpsc::UnboundedSender<AppCommand>,
    hotkey_state: SharedHotkeyState,
    pub settings_window: Option<SettingsWindow>,
    pub settings_window_id: Option<WindowId>,
    /// Where the user last dragged Settings, in logical px; kept until Sonori quits.
    settings_position: Option<(f64, f64)>,
    /// Reused across Settings opens to skip repeated system font scans.
    settings_font_system: Option<glyphon::FontSystem>,
    window_drag: Option<WindowDragState>,
    /// When the overlay was first seen without a live output; see `check_orphaned_windows`.
    orphaned_since: Option<Instant>,
    /// Whether an overlay was ever created. The first failure exits with a clear
    /// message; later ones (e.g. after output hotplug) are retried.
    overlay_created: bool,
    delivery: SharedDelivery,
    menu: SharedMenuControl,
    /// Exists while cursor mode is active; see `cursor_mode_active`.
    cursor_overlay: Option<CursorOverlay>,
    /// Created on first use and shared by every window.
    gpu: Option<super::gpu_utils::Gpu>,
}

#[derive(Debug, Clone, Copy)]
struct WindowDragState {
    window_id: WindowId,
    position: LogicalPosition<f64>,
    scale_factor: f64,
    grab_offset: LogicalPosition<f64>,
    latest_pointer_position: LogicalPosition<f64>,
    pending_delta_x: f64,
    pending_delta_y: f64,
    monitor_size: LogicalSize<u32>,
    window_size: LogicalSize<u32>,
    pointer_event_count: u32,
    raw_event_count: u32,
    update_count: u32,
    debug_enabled: bool,
}

impl WindowApp {
    /// Drops overlays that no live output shows, so `about_to_wait` recreates them.
    /// A layer surface can vanish without a `CloseRequested` (e.g. output hotplug),
    /// and sctk keeps the dead output in the surface's list, so check both.
    fn check_orphaned_windows(&mut self, event_loop: &dyn ActiveEventLoop) {
        let monitors: Vec<MonitorHandle> = event_loop.available_monitors().collect();
        let orphaned = self.windows.values().any(|w| {
            w.window
                .current_monitor()
                .is_none_or(|current| !monitors.contains(&current))
        });

        if !orphaned {
            self.orphaned_since = None;
            return;
        }

        let since = *self.orphaned_since.get_or_insert_with(Instant::now);
        if since.elapsed() >= ORPHAN_GRACE {
            eprintln!("Overlay has no live output; recreating the window");
            self.windows.clear();
            self.window_drag = None;
            self.orphaned_since = None;
        }
    }

    fn open_settings_window(&mut self, event_loop: &dyn ActiveEventLoop) {
        if self.settings_window.is_some() {
            return;
        }

        let attrs = settings_attributes(event_loop, self.settings_position);
        // Window drags follow relative pointer motion.
        event_loop.listen_device_events(DeviceEvents::Always);

        let gpu = match self.shared_gpu() {
            Ok(gpu) => gpu,
            Err(e) => {
                eprintln!("Settings window unavailable: {e}");
                return;
            }
        };
        match event_loop.create_window(attrs) {
            Ok(window) => {
                let handles = SettingsHandles {
                    backend_command_tx: self.backend_command_tx.clone(),
                    backend_status: self.backend_status.clone(),
                    hotkey_state: self.hotkey_state.clone(),
                    app_tx: self.app_tx.clone(),
                    recording: self.recording.clone(),
                    audio_data: self.audio_data.clone(),
                    magic_mode_enabled: self.magic_mode_enabled.clone(),
                    transcription_mode: self.transcription_mode_ref.clone(),
                };
                let settings_win = match SettingsWindow::new(
                    window,
                    &gpu,
                    &self.config,
                    handles,
                    self.settings_position,
                    &mut self.settings_font_system,
                ) {
                    Ok(settings_win) => settings_win,
                    Err(e) => {
                        eprintln!("{}", e);
                        return;
                    }
                };
                let id = settings_win.window.id();
                self.settings_window_id = Some(id);
                self.settings_window = Some(settings_win);
            }
            Err(e) => {
                eprintln!("Failed to create settings window: {}", e);
            }
        }
    }

    /// Drops every window and the lost device. The rest of `about_to_wait`
    /// builds the overlay again on a new device; Settings opens again if it was open.
    fn drop_lost_gpu(&mut self, event_loop: &dyn ActiveEventLoop) {
        eprintln!("GPU device lost; rebuilding the windows on a new device");
        let settings_open = if let Some(sw) = self.settings_window.take() {
            self.settings_position = sw.position();
            self.settings_font_system = Some(sw.into_font_system());
            true
        } else {
            false
        };
        self.settings_window_id = None;
        self.cursor_overlay = None;
        self.windows.clear();
        self.window_drag = None;
        self.gpu = None;
        if settings_open {
            self.open_settings_window(event_loop);
        }
    }

    fn shared_gpu(&mut self) -> Result<super::gpu_utils::Gpu, String> {
        if let Some(gpu) = &self.gpu {
            return Ok(gpu.clone());
        }
        let gpu = super::gpu_utils::Gpu::new()?;
        let info = gpu.adapter.get_info();
        println!(
            "UI GPU: {} ({:?}, {:?})",
            info.name, info.device_type, info.backend
        );
        self.gpu = Some(gpu.clone());
        Ok(gpu)
    }

    /// Cursor mode needs layer shell and a session that ends, so it applies on
    /// Wayland in manual mode only; otherwise the fixed overlay shows.
    fn cursor_mode_active(&self, event_loop: &dyn ActiveEventLoop) -> bool {
        self.config.ui_config.display_mode == DisplayMode::Cursor
            && event_loop.is_wayland()
            && speechcore::TranscriptionMode::from_u8(
                self.transcription_mode_ref.load(Ordering::Relaxed),
            ) == speechcore::TranscriptionMode::Manual
    }

    /// Swaps between the fixed overlay and the cursor overlay as the mode requires.
    /// Returns whether cursor mode is active.
    fn sync_display_mode(&mut self, event_loop: &dyn ActiveEventLoop) -> bool {
        let active = self.cursor_mode_active(event_loop);
        self.menu.set_available(active);
        if !active {
            self.cursor_overlay = None;
            return false;
        }
        if !self.windows.is_empty() {
            self.windows.clear();
            self.window_drag = None;
        }
        if self.cursor_overlay.is_none() {
            let (Some(recording), Some(audio_data)) = (&self.recording, &self.audio_data) else {
                return false;
            };
            let handles = CursorOverlayHandles {
                recording: recording.clone(),
                audio_data: audio_data.clone(),
                backend_status: self.backend_status.clone(),
                delivery: self.delivery.clone(),
                magic_mode_enabled: self.magic_mode_enabled.clone(),
                manual_session_sender: self.manual_session_sender.clone(),
                app_tx: self.app_tx.clone(),
                menu: self.menu.clone(),
                hotkey: self.hotkey_state.clone(),
            };
            let overlay = self
                .shared_gpu()
                .and_then(|gpu| CursorOverlay::new(handles, &self.config, gpu));
            match overlay {
                Ok(overlay) => self.cursor_overlay = Some(overlay),
                Err(e) => {
                    // Fall back for this run, so the next poll does not retry.
                    eprintln!("Cursor mode unavailable, using the overlay: {e}");
                    self.config.ui_config.display_mode = DisplayMode::Overlay;
                    self.menu.set_available(false);
                    return false;
                }
            }
        }
        true
    }

    /// Saves settings changed in the cursor-mode menu and opens Settings on request.
    fn apply_cursor_menu_requests(&mut self, event_loop: &dyn ActiveEventLoop) {
        if let Some(section) = self.menu.take_settings_request() {
            self.open_settings_window(event_loop);
            if let (Some(section), Some(settings)) = (section, self.settings_window.as_mut()) {
                settings.show_section(section);
            }
        }
        let Some(overlay) = self.cursor_overlay.as_mut() else {
            return;
        };
        let changes = overlay.take_config_changes();
        let open_settings = overlay.take_settings_request();
        for change in changes {
            // Change only this field on disk, so other edits to the file survive.
            let (mut on_disk, _) = crate::config::read_app_config_with_path();
            change.apply(&mut on_disk);
            if let Err(e) = crate::config::write_app_config(&on_disk) {
                eprintln!("Failed to save a menu setting: {e}");
                if let Some(status) = &self.backend_status {
                    status
                        .write()
                        .report_error(format!("Setting not saved: {e}"));
                }
            }
            let mut config = self.config.clone();
            change.apply(&mut config);
            if let (MenuChange::Model { .. }, Some(tx)) = (&change, &self.backend_command_tx) {
                let _ = tx.send(speechcore::BackendCommand::Reload {
                    backend_config: config.backend_config.clone(),
                    model_name: config.general_config.model.clone(),
                });
            }
            self.apply_runtime_config(event_loop, config);
        }
        if open_settings {
            self.open_settings_window(event_loop);
        }
    }

    fn drag_modifier_active(&self) -> bool {
        let modifiers = self.current_modifiers.state();
        modifiers.alt_key() || modifiers.meta_key()
    }

    fn begin_window_drag(
        &mut self,
        event_loop: &dyn ActiveEventLoop,
        window_id: WindowId,
        pointer_position: winit::dpi::PhysicalPosition<f64>,
    ) -> bool {
        let Some(window) = self.windows.get(&window_id) else {
            return false;
        };

        let Some(physical_monitor_size) = current_monitor_size(event_loop) else {
            return false;
        };

        let scale_factor = window.window.scale_factor();
        let monitor_size = physical_monitor_size.to_logical::<u32>(scale_factor);
        let window_size = LogicalSize::new(window.fixed_window_width, window.fixed_window_height);
        let start_position =
            configured_window_position(&self.config.display_config, monitor_size, window_size);

        if event_loop.is_wayland() {
            set_wayland_layer_custom_positioning(window.window.as_ref());
        }

        let pointer_position = pointer_position.to_logical(scale_factor);
        let debug_enabled = std::env::var_os(DRAG_DEBUG_ENV).is_some();

        if debug_enabled {
            eprintln!(
                "drag:start scale={scale_factor:.3} pos=({}, {}) pointer=({:.1}, {:.1}) monitor=({}, {}) window=({}, {})",
                start_position.x,
                start_position.y,
                pointer_position.x,
                pointer_position.y,
                monitor_size.width,
                monitor_size.height,
                window_size.width,
                window_size.height
            );
        }

        self.window_drag = Some(WindowDragState {
            window_id,
            position: LogicalPosition::new(start_position.x as f64, start_position.y as f64),
            scale_factor,
            grab_offset: pointer_position,
            latest_pointer_position: pointer_position,
            pending_delta_x: 0.0,
            pending_delta_y: 0.0,
            monitor_size,
            window_size,
            pointer_event_count: 0,
            raw_event_count: 0,
            update_count: 0,
            debug_enabled,
        });

        self.move_window_to(window_id, start_position);
        true
    }

    fn queue_window_drag_pointer_position(
        &mut self,
        window_id: WindowId,
        pointer_position: winit::dpi::PhysicalPosition<f64>,
    ) {
        let Some(window) = self.windows.get(&window_id) else {
            return;
        };

        if let Some(drag) = self.window_drag.as_mut() {
            if drag.window_id != window_id {
                return;
            }

            let pointer_position: LogicalPosition<f64> =
                pointer_position.to_logical(drag.scale_factor);
            drag.latest_pointer_position = pointer_position;
            drag.pointer_event_count = drag.pointer_event_count.saturating_add(1);

            window.window.request_redraw();
        }
    }

    fn queue_window_drag_raw_motion(&mut self, delta: (f64, f64)) {
        let Some(drag) = self.window_drag.as_mut() else {
            return;
        };

        drag.pending_delta_x += delta.0 * DRAG_RAW_MOTION_SCALE;
        drag.pending_delta_y += delta.1 * DRAG_RAW_MOTION_SCALE;
        drag.raw_event_count = drag.raw_event_count.saturating_add(1);

        if let Some(window) = self.windows.get(&drag.window_id) {
            window.window.request_redraw();
        }
    }

    fn apply_queued_window_drag(&mut self, window_id: WindowId) -> bool {
        let Some((window_id, position)) = self.window_drag.as_mut().and_then(|drag| {
            if drag.window_id != window_id {
                return None;
            }

            if drag.pending_delta_x == 0.0 && drag.pending_delta_y == 0.0 {
                return None;
            }

            let pointer_error_x = drag.latest_pointer_position.x - drag.grab_offset.x;
            let pointer_error_y = drag.latest_pointer_position.y - drag.grab_offset.y;
            let catch_up_x = bounded_drag_catch_up(pointer_error_x, drag.pending_delta_x);
            let catch_up_y = bounded_drag_catch_up(pointer_error_y, drag.pending_delta_y);
            let delta_x =
                (drag.pending_delta_x + catch_up_x).clamp(-DRAG_MAX_FRAME_DELTA_PX, DRAG_MAX_FRAME_DELTA_PX);
            let delta_y =
                (drag.pending_delta_y + catch_up_y).clamp(-DRAG_MAX_FRAME_DELTA_PX, DRAG_MAX_FRAME_DELTA_PX);

            drag.pending_delta_x = 0.0;
            drag.pending_delta_y = 0.0;

            drag.position.x += delta_x;
            drag.position.y += delta_y;
            drag.position =
                clamp_window_position_f64(drag.position, drag.monitor_size, drag.window_size);
            drag.update_count = drag.update_count.saturating_add(1);
            let rounded_position = round_window_position(drag.position);

            if drag.debug_enabled {
                eprintln!(
                    "drag:move update={} pointer_events={} raw_events={} raw=({:.1}, {:.1}) pointer=({:.1}, {:.1}) error=({:.1}, {:.1}) catch_up=({:.1}, {:.1}) applied=({:.1}, {:.1}) pos=({}, {})",
                    drag.update_count,
                    drag.pointer_event_count,
                    drag.raw_event_count,
                    delta_x - catch_up_x,
                    delta_y - catch_up_y,
                    drag.latest_pointer_position.x,
                    drag.latest_pointer_position.y,
                    pointer_error_x,
                    pointer_error_y,
                    catch_up_x,
                    catch_up_y,
                    delta_x,
                    delta_y,
                    rounded_position.x,
                    rounded_position.y
                );
            }

            Some((drag.window_id, rounded_position))
        }) else {
            return false;
        };

        self.move_window_to(window_id, position);
        true
    }

    fn end_window_drag(&mut self, window_id: WindowId) -> bool {
        self.apply_queued_window_drag(window_id);

        let Some(drag) = self.window_drag else {
            return false;
        };

        if drag.window_id != window_id {
            return false;
        }

        self.window_drag = None;
        let position = round_window_position(drag.position);
        if drag.debug_enabled {
            eprintln!(
                "drag:end pos=({}, {}) pointer_events={} raw_events={} updates={}",
                position.x,
                position.y,
                drag.pointer_event_count,
                drag.raw_event_count,
                drag.update_count
            );
        }
        self.persist_custom_window_position(position);
        true
    }

    fn move_window_to(&self, window_id: WindowId, position: LogicalPosition<i32>) {
        if let Some(window) = self.windows.get(&window_id) {
            if let Some(wayland_window) = window
                .window
                .as_ref()
                .cast_ref::<winit::platform::wayland::Window>()
            {
                wayland_window.set_anchor(Anchor::TOP | Anchor::LEFT);
                wayland_window.set_margin(position.y, 0, 0, position.x);
            } else {
                window.window.set_outer_position(position.into());
            }
            window.window.request_redraw();
        }
    }

    fn persist_custom_window_position(&mut self, position: LogicalPosition<i32>) {
        let custom_position = CustomWindowPosition {
            x: position.x,
            y: position.y,
        };

        self.config.display_config.window_position = WindowPosition::Custom;
        self.config.display_config.custom_window_position = Some(custom_position);

        let (mut app_config, _) = crate::config::read_app_config_with_path();
        app_config.display_config.window_position = WindowPosition::Custom;
        app_config.display_config.custom_window_position = Some(custom_position);

        if let Err(e) = crate::config::write_app_config(&app_config) {
            eprintln!("Failed to persist dragged window position: {}", e);
            if let Some(status) = &self.backend_status {
                status
                    .write()
                    .report_error(format!("Window position not saved: {e}"));
            }
        }
    }

    fn apply_runtime_config(&mut self, event_loop: &dyn ActiveEventLoop, config: AppConfig) {
        self.config_tx.send_replace(config.clone());
        let display_config = config.display_config.clone();
        let ui_config = config.ui_config.clone();
        self.config = config;
        if let Some(overlay) = self.cursor_overlay.as_mut() {
            overlay.apply_config(&self.config);
        }
        if let Some(settings) = self.settings_window.as_mut() {
            settings.sync_config(&self.config);
        }

        let physical_monitor_size = current_monitor_size(event_loop);
        let window_ids: Vec<WindowId> = self.windows.keys().copied().collect();
        for window_id in window_ids {
            let position = {
                let Some(window) = self.windows.get_mut(&window_id) else {
                    continue;
                };

                window.apply_runtime_config(&display_config, &ui_config);

                let Some(physical_monitor_size) = physical_monitor_size else {
                    continue;
                };
                let scale_factor = window.window.scale_factor();
                let monitor_size = physical_monitor_size.to_logical::<u32>(scale_factor);
                let window_size =
                    LogicalSize::new(window.fixed_window_width, window.fixed_window_height);
                Some(configured_window_position(
                    &display_config,
                    monitor_size,
                    window_size,
                ))
            };

            if let Some(position) = position {
                self.move_window_to(window_id, position);
            }
        }
    }
}

/// Starts or stops a manual session, or pauses or resumes realtime capture.
fn send_toggle(sender: &Option<tokio::sync::mpsc::Sender<speechcore::ManualSessionCommand>>) {
    let Some(sender) = sender.clone() else {
        return;
    };
    tokio::spawn(async move {
        if let Err(e) = sender.send(speechcore::ManualSessionCommand::Toggle).await {
            eprintln!("Failed to send toggle command: {}", e);
        }
    });
}

/// Flips between manual and realtime mode when no overlay window can do it.
fn send_mode_switch(
    sender: &Option<tokio::sync::mpsc::Sender<speechcore::ManualSessionCommand>>,
    mode: &AtomicU8,
) {
    let Some(sender) = sender.clone() else {
        return;
    };
    let new_mode = match speechcore::TranscriptionMode::from_u8(mode.load(Ordering::Relaxed)) {
        speechcore::TranscriptionMode::RealTime => speechcore::TranscriptionMode::Manual,
        speechcore::TranscriptionMode::Manual => speechcore::TranscriptionMode::RealTime,
    };
    tokio::spawn(async move {
        if let Err(e) = sender
            .send(speechcore::ManualSessionCommand::SwitchMode(new_mode))
            .await
        {
            eprintln!("Failed to send mode switch command: {}", e);
        }
    });
}

fn current_monitor_size(event_loop: &dyn ActiveEventLoop) -> Option<PhysicalSize<u32>> {
    event_loop
        .available_monitors()
        .next()
        .and_then(|monitor| monitor.current_video_mode())
        .map(|mode| mode.size())
}

fn configured_window_position(
    display_config: &DisplayConfig,
    monitor_size: LogicalSize<u32>,
    window_size: LogicalSize<u32>,
) -> LogicalPosition<i32> {
    if display_config.window_position == WindowPosition::Custom {
        if let Some(position) = display_config.custom_window_position {
            return clamp_window_position(
                LogicalPosition::new(position.x, position.y),
                monitor_size,
                window_size,
            );
        }
    }

    preset_window_position(display_config.window_position, monitor_size, window_size)
}

fn preset_window_position(
    position: WindowPosition,
    monitor_size: LogicalSize<u32>,
    window_size: LogicalSize<u32>,
) -> LogicalPosition<i32> {
    let monitor_width = monitor_size.width as i32;
    let monitor_height = monitor_size.height as i32;
    let window_width = window_size.width as i32;
    let window_height = window_size.height as i32;

    let left = MARGIN;
    let center_x = (monitor_width - window_width) / 2;
    let right = monitor_width - window_width - MARGIN;
    let top = MARGIN;
    let center_y = (monitor_height - window_height) / 2;
    let bottom = monitor_height - window_height - MARGIN;

    let (x, y) = match position {
        WindowPosition::BottomLeft => (left, bottom),
        WindowPosition::BottomCenter => (center_x, bottom),
        WindowPosition::BottomRight => (right, bottom),
        WindowPosition::TopLeft => (left, top),
        WindowPosition::TopCenter => (center_x, top),
        WindowPosition::TopRight => (right, top),
        WindowPosition::MiddleLeft => (left, center_y),
        WindowPosition::MiddleCenter => (center_x, center_y),
        WindowPosition::MiddleRight => (right, center_y),
        WindowPosition::Custom => (center_x, bottom),
    };

    clamp_window_position(LogicalPosition::new(x, y), monitor_size, window_size)
}

fn wayland_anchor_for_position(position: WindowPosition) -> Anchor {
    match position {
        WindowPosition::BottomLeft => Anchor::BOTTOM | Anchor::LEFT,
        WindowPosition::BottomCenter => Anchor::BOTTOM,
        WindowPosition::BottomRight => Anchor::BOTTOM | Anchor::RIGHT,
        WindowPosition::TopLeft => Anchor::TOP | Anchor::LEFT,
        WindowPosition::TopCenter => Anchor::TOP,
        WindowPosition::TopRight => Anchor::TOP | Anchor::RIGHT,
        WindowPosition::MiddleLeft => Anchor::LEFT,
        WindowPosition::MiddleCenter => Anchor::empty(),
        WindowPosition::MiddleRight => Anchor::RIGHT,
        WindowPosition::Custom => Anchor::TOP | Anchor::LEFT,
    }
}

fn clamp_window_position(
    position: LogicalPosition<i32>,
    monitor_size: LogicalSize<u32>,
    window_size: LogicalSize<u32>,
) -> LogicalPosition<i32> {
    let max_x = (monitor_size.width as i32 - window_size.width as i32 - DRAG_EDGE_INSET_PX).max(0);
    let max_y =
        (monitor_size.height as i32 - window_size.height as i32 - DRAG_EDGE_INSET_PX).max(0);
    let min_x = DRAG_EDGE_INSET_PX.min(max_x);
    let min_y = DRAG_EDGE_INSET_PX.min(max_y);

    LogicalPosition::new(
        position.x.clamp(min_x, max_x),
        position.y.clamp(min_y, max_y),
    )
}

fn clamp_window_position_f64(
    position: LogicalPosition<f64>,
    monitor_size: LogicalSize<u32>,
    window_size: LogicalSize<u32>,
) -> LogicalPosition<f64> {
    let inset = DRAG_EDGE_INSET_PX as f64;
    let max_x = (monitor_size.width as f64 - window_size.width as f64 - inset).max(0.0);
    let max_y = (monitor_size.height as f64 - window_size.height as f64 - inset).max(0.0);
    let min_x = inset.min(max_x);
    let min_y = inset.min(max_y);

    LogicalPosition::new(
        position.x.clamp(min_x, max_x),
        position.y.clamp(min_y, max_y),
    )
}

fn round_window_position(position: LogicalPosition<f64>) -> LogicalPosition<i32> {
    LogicalPosition::new(position.x.round() as i32, position.y.round() as i32)
}

pub(super) fn bounded_drag_catch_up(pointer_error: f64, raw_delta: f64) -> f64 {
    if pointer_error == 0.0 || raw_delta == 0.0 || pointer_error.signum() != raw_delta.signum() {
        return 0.0;
    }

    let max_from_raw = raw_delta.abs() * DRAG_MAX_CATCH_UP_TO_RAW_RATIO;
    let correction = (pointer_error.abs() * DRAG_CATCH_UP_FACTOR)
        .min(DRAG_MAX_CATCH_UP_PX)
        .min(max_from_raw);

    raw_delta.signum() * correction
}

fn layer_shell_margin(
    display_config: &DisplayConfig,
    monitor_size: LogicalSize<u32>,
    window_size: LogicalSize<u32>,
) -> (i32, i32, i32, i32) {
    if display_config.window_position == WindowPosition::Custom {
        let position = configured_window_position(display_config, monitor_size, window_size);
        return (position.y, 0, 0, position.x);
    }

    (MARGIN, MARGIN, MARGIN, MARGIN)
}

fn set_wayland_layer_custom_positioning(window: &dyn winit::window::Window) {
    if let Some(wayland_window) = window.cast_ref::<winit::platform::wayland::Window>() {
        wayland_window.set_anchor(Anchor::TOP | Anchor::LEFT);
    }
}

impl ApplicationHandler for WindowApp {
    fn resumed(&mut self, event_loop: &dyn ActiveEventLoop) {
        // Check running flag on resume and exit if shutting down
        if let Some(running) = &self.running {
            if !running.load(std::sync::atomic::Ordering::Relaxed) {
                println!("App resumed but running flag is false - exiting event loop");
                event_loop.exit();
            }
        }
    }

    fn device_event(
        &mut self,
        _event_loop: &dyn ActiveEventLoop,
        _device_id: Option<DeviceId>,
        event: DeviceEvent,
    ) {
        if let DeviceEvent::PointerMotion { delta } = event {
            self.queue_window_drag_raw_motion(delta);
            if let Some(settings) = self.settings_window.as_mut() {
                settings.raw_motion(delta);
            }
        }
    }

    fn about_to_wait(&mut self, event_loop: &dyn ActiveEventLoop) {
        // Periodic check when event loop is idle - ensures shutdown happens even without events
        if let Some(running) = &self.running {
            if !running.load(std::sync::atomic::Ordering::Relaxed) {
                println!("Event loop idle but running flag is false - exiting event loop");
                event_loop.exit();
                return;
            }
        }

        if self.gpu.as_ref().is_some_and(|gpu| gpu.lost.get()) {
            self.drop_lost_gpu(event_loop);
        }

        // An idle overlay renders no frames, so this wake-up is what notices new
        // transcripts, status changes, a lost overlay, or a cleared running flag.
        let cursor_mode = self.sync_display_mode(event_loop);
        if let Some(overlay) = &mut self.cursor_overlay {
            overlay.poll(event_loop);
        }
        self.apply_cursor_menu_requests(event_loop);
        let overlay_shown = self
            .cursor_overlay
            .as_ref()
            .is_some_and(|overlay| !overlay.is_hidden());
        let poll_interval = if overlay_shown {
            CURSOR_POLL_INTERVAL
        } else {
            IDLE_POLL_INTERVAL
        };
        event_loop.set_control_flow(ControlFlow::wait_duration(poll_interval));
        if let Some(settings) = self.settings_window.as_mut() {
            settings.poll();
        }
        self.check_orphaned_windows(event_loop);
        for window in self.windows.values() {
            if window.needs_redraw() {
                window.window.request_redraw();
            }
        }

        // can_create_surfaces() gives up silently when no monitor is advertised yet
        // (niri drops outputs while they are powered off), which would leave us
        // running headless forever. Retry until we actually have a window.
        if !cursor_mode && self.windows.is_empty() {
            self.can_create_surfaces(event_loop);
        }

        // Process tray commands if available
        let mut tray_commands = Vec::new();
        if let Some(tray_rx) = &mut self.tray_command_rx {
            while let Ok(command) = tray_rx.try_recv() {
                tray_commands.push(command);
            }
        }
        for command in tray_commands {
            match command {
                crate::system_tray::TrayCommand::ToggleRecording
                | crate::system_tray::TrayCommand::ToggleManualSession => {
                    send_toggle(&self.manual_session_sender);
                }
                crate::system_tray::TrayCommand::SwitchMode => {
                    // Switch between manual and real-time modes
                    if self.windows.is_empty() {
                        send_mode_switch(&self.manual_session_sender, &self.transcription_mode_ref);
                    }
                    for window in self.windows.values_mut() {
                        window.toggle_mode();
                    }
                }
                crate::system_tray::TrayCommand::OpenSettings => {
                    self.open_settings_window(event_loop);
                }
                crate::system_tray::TrayCommand::Quit => {
                    println!("Quit requested from system tray");
                    if let Some(running) = &self.running {
                        running.store(false, std::sync::atomic::Ordering::Relaxed);
                    }
                    event_loop.exit();
                }
            }
        }
    }

    fn can_create_surfaces(&mut self, event_loop: &dyn ActiveEventLoop) {
        if self.cursor_mode_active(event_loop) {
            return;
        }
        let window_attributes = WindowAttributes::default()
            .with_decorations(false)
            .with_transparent(true);

        if let Some((_, screen)) = event_loop.available_monitors().enumerate().next() {
            let Some(mode) = screen.current_video_mode() else {
                return;
            };
            let window_attributes = window_attributes.clone();
            let backend_name = match self.config.backend_config.backend {
                speechcore::BackendType::CTranslate2 => "CTranslate2",
                speechcore::BackendType::WhisperCpp => "WhisperCpp",
                speechcore::BackendType::Moonshine => "Moonshine",
                speechcore::BackendType::Parakeet => "Parakeet",
                speechcore::BackendType::Nemotron => "Nemotron",
                speechcore::BackendType::Granite => "Granite",
                speechcore::BackendType::TinyAsr => "TinyASR",
            }
            .to_string();
            let model_name = self.config.general_config.model.clone();
            let gpu = match self.shared_gpu() {
                Ok(gpu) => gpu,
                Err(e) => {
                    eprintln!("{e}");
                    return;
                }
            };
            let created = create_window(
                event_loop,
                window_attributes.with_title("Sonori"),
                1.0,
                mode,
                screen,
                self.running.clone(),
                self.recording.clone(),
                self.magic_mode_enabled.clone(),
                speechcore::TranscriptionMode::from_u8(
                    self.transcription_mode_ref.load(Ordering::Relaxed),
                ),
                self.manual_session_sender.clone(),
                self.transcription_mode_ref.clone(),
                &self.config.display_config,
                &self.config.ui_config,
                crate::enhancement::COMPILED && self.config.enhancement_config.enabled,
                &backend_name,
                &model_name,
                self.backend_status.clone(),
                self.backend_command_tx.clone(),
                self.app_tx.clone(),
                self.hotkey_state.clone(),
                gpu,
            );
            let mut window_state = match created {
                Ok(window_state) => window_state,
                Err(e) if !self.overlay_created => {
                    eprintln!("{e}");
                    std::process::exit(1);
                }
                Err(e) => {
                    // about_to_wait retries while no window exists.
                    eprintln!("{e}; retrying");
                    return;
                }
            };
            self.overlay_created = true;

            if let Some(audio_data) = &self.audio_data {
                window_state.set_audio_data(audio_data.clone());
            }

            let window_id = window_state.window.id();
            self.windows.insert(window_id, window_state);
        }
    }

    fn window_event(
        &mut self,
        event_loop: &dyn ActiveEventLoop,
        window_id: WindowId,
        event: WindowEvent,
    ) {
        // IMMEDIATE: Check running flag and exit event loop if shutting down
        if let Some(running) = &self.running {
            if !running.load(std::sync::atomic::Ordering::Relaxed) {
                println!("Running flag is false - exiting event loop immediately");
                event_loop.exit();
                return;
            }
        }
        if let Some(overlay) = self.cursor_overlay.as_mut() {
            if overlay.owns(window_id) {
                overlay.handle_event(window_id, event);
                return;
            }
        }
        // Route events to settings window if it's the target
        if Some(window_id) == self.settings_window_id {
            let mut applied_config = None;
            let mut mode_request = None;
            let mut close_settings = false;

            if let Some(sw) = &mut self.settings_window {
                match event {
                    // Layer-shell compositors may emit CloseRequested when focus moves
                    // away from the settings surface. Keep settings open unless the
                    // user closes it with Escape or the close button.
                    WindowEvent::CloseRequested => sw.window.request_redraw(),
                    WindowEvent::SurfaceResized(size) => sw.resize(size.width, size.height),
                    WindowEvent::RedrawRequested => sw.draw(),
                    WindowEvent::ModifiersChanged(modifiers) => self.current_modifiers = modifiers,
                    WindowEvent::KeyboardInput { ref event, .. }
                        if event.state == ElementState::Pressed =>
                    {
                        sw.key(event);
                    }
                    WindowEvent::PointerButton {
                        state,
                        position,
                        button,
                        ..
                    } if button.mouse_button() == MouseButton::Left => {
                        if state == ElementState::Pressed {
                            sw.press(position);
                        } else {
                            sw.release();
                        }
                    }
                    WindowEvent::PointerMoved { position, .. } => sw.pointer_moved(position),
                    WindowEvent::PointerLeft { .. } => sw.pointer_left(),
                    WindowEvent::MouseWheel { delta, .. } => sw.scroll(delta),
                    _ => {}
                }
                applied_config = sw.take_applied_config();
                mode_request = sw.take_mode_request();
                close_settings = sw.close_requested();
            }

            if close_settings {
                if let Some(sw) = self.settings_window.take() {
                    self.settings_position = sw.position();
                    self.settings_font_system = Some(sw.into_font_system());
                }
                self.settings_window_id = None;
            }
            if let Some(config) = applied_config {
                self.apply_runtime_config(event_loop, config);
            }
            let current = speechcore::TranscriptionMode::from_u8(
                self.transcription_mode_ref.load(Ordering::Relaxed),
            );
            if mode_request.is_some_and(|mode| mode != current) {
                send_mode_switch(&self.manual_session_sender, &self.transcription_mode_ref);
            }
            return;
        }

        match event {
            WindowEvent::ModifiersChanged(modifiers) => {
                // Update modifiers without borrowing the window
                self.current_modifiers = modifiers;
                return;
            }
            WindowEvent::KeyboardInput {
                event:
                    KeyEvent {
                        physical_key: PhysicalKey::Code(key_code),
                        state: ElementState::Pressed,
                        ..
                    },
                ..
            } => {
                // Tab - Toggle manual session (X11 only: the Wayland overlay never
                // takes keyboard focus)
                if key_code == KeyCode::Tab {
                    let current_mode = speechcore::TranscriptionMode::from_u8(
                        self.transcription_mode_ref.load(Ordering::Relaxed),
                    );
                    if current_mode == speechcore::TranscriptionMode::Manual {
                        send_toggle(&self.manual_session_sender);
                    }
                }
                return;
            }
            _ => {}
        }

        if let WindowEvent::PointerButton { button, state, .. } = &event {
            let mouse_button = (*button).mouse_button();
            if mouse_button == MouseButton::Left {
                if *state == ElementState::Released && self.end_window_drag(window_id) {
                    return;
                }

                if *state == ElementState::Pressed && self.drag_modifier_active() {
                    if let WindowEvent::PointerButton { position, .. } = &event {
                        if self.begin_window_drag(event_loop, window_id, *position) {
                            return;
                        }
                    }
                }
            }
        }

        if let WindowEvent::PointerMoved { position, .. } = &event {
            if self
                .window_drag
                .is_some_and(|drag| drag.window_id == window_id)
            {
                self.queue_window_drag_pointer_position(window_id, *position);
                return;
            }
        }

        if matches!(event, WindowEvent::RedrawRequested) {
            self.apply_queued_window_drag(window_id);
        }

        // Handle other window events
        let mut drop_overlay = false;
        if let Some(window) = self.windows.get_mut(&window_id) {
            match event {
                // A Wayland layer surface is closed by the compositor (e.g. its output
                // went away), never by the user, so build a new one instead of quitting.
                WindowEvent::CloseRequested if event_loop.is_wayland() => {
                    println!("Overlay surface closed by the compositor; recreating it");
                    drop_overlay = true;
                }
                WindowEvent::CloseRequested => {
                    println!("Window close requested");
                    // First quit to set the running flag to false
                    window.quit();
                    // Don't call event_loop.exit() here as it can cause segfaults
                    // The shutdown monitor task will detect the running flag and exit properly
                }
                WindowEvent::SurfaceResized(size) => {
                    window.resize(size.width, size.height);
                }
                WindowEvent::RedrawRequested => {
                    window.draw(window.config.width);
                }
                WindowEvent::MouseWheel { delta, .. } => {
                    window.handle_scroll(delta);
                }
                WindowEvent::PointerMoved { position, .. } => {
                    window.handle_cursor_moved(position);
                }
                WindowEvent::PointerButton {
                    button,
                    state,
                    position,
                    ..
                } => {
                    window.handle_mouse_input(
                        button.mouse_button(),
                        state,
                        position,
                        Some(event_loop),
                    );
                }
                WindowEvent::PointerLeft { .. } => {
                    window.handle_cursor_leave();
                }
                _ => {}
            }
        }
        if drop_overlay {
            // about_to_wait creates a new overlay while none exists.
            self.windows.remove(&window_id);
            self.window_drag = None;
            return;
        }

        // Check if settings was requested (outside the window borrow scope)
        let settings_requested = self
            .windows
            .get_mut(&window_id)
            .map(|w| w.check_settings_requested())
            .unwrap_or(false);
        if settings_requested {
            self.open_settings_window(event_loop);
        }
    }
}

fn create_window(
    ev: &dyn ActiveEventLoop,
    w: WindowAttributes,
    scale_factor: f64,
    monitor_mode: VideoMode,
    _monitor: MonitorHandle,
    running: Option<Arc<AtomicBool>>,
    recording: Option<Arc<AtomicBool>>,
    magic_mode_enabled: Option<Arc<AtomicBool>>,
    transcription_mode: speechcore::TranscriptionMode,
    manual_session_sender: Option<tokio::sync::mpsc::Sender<speechcore::ManualSessionCommand>>,
    transcription_mode_ref: Arc<AtomicU8>,
    display_config: &crate::config::DisplayConfig,
    ui_config: &crate::config::UiConfig,
    enhancement_enabled: bool,
    backend_name: &str,
    model_name: &str,
    backend_status: Option<Arc<RwLock<BackendStatus>>>,
    backend_command_tx: Option<tokio::sync::mpsc::UnboundedSender<speechcore::BackendCommand>>,
    app_tx: tokio::sync::mpsc::UnboundedSender<AppCommand>,
    hotkey_state: SharedHotkeyState,
    gpu: super::gpu_utils::Gpu,
) -> Result<WindowState, String> {
    // Get monitor dimensions from video mode
    let monitor_size = monitor_mode.size();
    let monitor_width = monitor_size.width;
    let monitor_height = monitor_size.height;

    // Calculate 10% of screen size
    let window_width = (monitor_width as f32 * 0.10) as u32;
    let window_height = (monitor_height as f32 * 0.10) as u32;

    // Ensure minimum viable size (240x174 as current minimum)
    let window_width = window_width.max(240);
    let window_height = window_height.max(174);

    let dynamic_size = PhysicalSize::new(window_width, window_height);
    let logical_size = dynamic_size.to_logical::<i32>(scale_factor);

    // Calculate layout based on logical size (what the surface will actually be)
    let logical_width = logical_size.width.max(240) as u32;
    let logical_height = logical_size.height.max(174) as u32;

    // Calculate proportional layout (make spectrogram more rectangular)
    let spectrogram_width = logical_width;
    let spectrogram_height = (logical_height as f32 * 0.32) as u32;
    let status_bar_height = 20u32;
    let text_area_height =
        ((logical_height as f32 * 0.66) as u32).saturating_sub(status_bar_height);
    let gap = 0u32;

    // Set the fixed size in the window attributes
    let mut w = w.with_surface_size(logical_size);
    let logical_monitor_size = monitor_size.to_logical::<u32>(scale_factor);
    let positioning_window_size = LogicalSize::new(logical_width, logical_height);
    let initial_position = configured_window_position(
        display_config,
        logical_monitor_size,
        positioning_window_size,
    );

    // Never take keyboard focus: a click on Stop must leave the target app focused,
    // or the paste lands in the overlay.
    let keyboard_mode = KeyboardInteractivity::None;

    if ev.is_wayland() {
        // For Wayland, create platform-specific attributes using WindowAttributesWayland
        // Get anchor from display configuration
        let anchor = wayland_anchor_for_position(display_config.window_position);
        let (top_margin, right_margin, bottom_margin, left_margin) = layer_shell_margin(
            display_config,
            logical_monitor_size,
            positioning_window_size,
        );

        let wayland_attrs = WindowAttributesWayland::default()
            .with_layer_shell()
            .with_anchor(anchor)
            .with_layer(Layer::Overlay)
            .with_margin(top_margin, right_margin, bottom_margin, left_margin)
            // FIXME: Specifying output causes crashes on niri - let compositor choose
            // .with_output(monitor.native_id())
            .with_keyboard_interactivity(keyboard_mode);

        w = w
            .with_platform_attributes(Box::new(wayland_attrs))
            .with_resizable(false);
    } else {
        w = w
            .with_position(initial_position)
            .with_window_level(winit::window::WindowLevel::AlwaysOnTop)
            // Don't use fullscreen as it would override our fixed size
            // .with_fullscreen(Some(winit::window::Fullscreen::Borderless(None)))
            .with_resizable(false);
    }

    w = w.with_cursor(CursorIcon::Default);

    ev.listen_device_events(DeviceEvents::Always);

    let window = ev.create_window(w).map_err(|e| {
        if ev.is_wayland() {
            format!(
                "Failed to create the overlay window: {e}. On Wayland, Sonori needs the 
                 wlr-layer-shell protocol, which GNOME does not provide."
            )
        } else {
            format!("Failed to create the overlay window: {e}")
        }
    })?;
    WindowState::new(
        window,
        running,
        recording,
        magic_mode_enabled,
        transcription_mode,
        manual_session_sender,
        transcription_mode_ref,
        display_config,
        ui_config,
        logical_width,
        logical_height,
        spectrogram_width,
        spectrogram_height,
        text_area_height,
        gap,
        enhancement_enabled,
        backend_name,
        model_name,
        backend_status,
        backend_command_tx,
        app_tx,
        hotkey_state,
        gpu,
    )
}
