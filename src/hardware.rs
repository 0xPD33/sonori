//! Hardware GPU and memory detection shared by Setup, Settings, Magic Mode, and Doctor.
//! Probes Vulkan devices once (via `llama_cpp_2` when `magic-mode` is compiled in,
//! otherwise via `wgpu`) so every caller sees the same hardware summary and GPU availability.

use std::sync::OnceLock;

#[cfg(feature = "magic-mode")]
use llama_cpp_2::{list_llama_ggml_backend_devices, LlamaBackendDeviceType};
use speechcore::{BackendType, QuantizationLevel};

use crate::config::AppConfig;

const GIB: u64 = 1024 * 1024 * 1024;
/// Estimated VRAM for default Magic Mode (Gemma 4 E2B Q4_0 + KV cache + Vulkan scratch).
const MAGIC_VRAM_ESTIMATE_BYTES: u64 = 3_758_096_384; // 3.5 GiB
/// Reserve memory for Sonori's overlay UI, the desktop compositor, and fragmentation.
const GPU_HEADROOM_BYTES: u64 = GIB;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuVendor {
    Nvidia,
    Amd,
    Intel,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuKind {
    Discrete,
    Integrated,
}

#[derive(Debug, Clone)]
pub struct GpuDevice {
    pub name: String,
    pub backend: String,
    pub vendor: GpuVendor,
    pub kind: GpuKind,
    pub vram_total_bytes: u64,
    pub vram_free_bytes: u64,
    /// Conservative usable memory budget (caps integrated GPUs against system RAM).
    pub usable_memory_bytes: u64,
}

impl GpuDevice {
    pub fn short_label(&self) -> String {
        if self.usable_memory_bytes > 0 {
            let mem_kind = match self.kind {
                GpuKind::Discrete => "VRAM",
                GpuKind::Integrated => "shared",
            };
            format!(
                "{} ({} {})",
                self.name,
                format_gib(self.usable_memory_bytes),
                mem_kind
            )
        } else {
            self.name.clone()
        }
    }
}

#[derive(Debug, Clone)]
pub enum GpuAvailability {
    Available { device_summary: String },
    Unavailable(String),
}

impl GpuAvailability {
    pub fn is_available(&self) -> bool {
        matches!(self, Self::Available { .. })
    }

    pub fn reason(&self) -> Option<&str> {
        match self {
            Self::Available { .. } => None,
            Self::Unavailable(reason) => Some(reason.as_str()),
        }
    }
}

#[derive(Debug, Clone)]
pub struct GpuPlan {
    pub speech_gpu: bool,
    pub magic_gpu: bool,
    pub vram_tight: bool,
    pub notice: String,
}

#[derive(Debug, Clone)]
pub struct HardwareInfo {
    pub cpu_threads: usize,
    pub system_ram_bytes: u64,
    pub gpus: Vec<GpuDevice>,
}

/// Returns the cached hardware probe for this process.
pub fn probe() -> &'static HardwareInfo {
    static INFO: OnceLock<HardwareInfo> = OnceLock::new();
    INFO.get_or_init(detect_hardware)
}

impl HardwareInfo {
    /// Best hardware GPU (prefers discrete over integrated, then largest usable memory).
    pub fn best_gpu(&self) -> Option<&GpuDevice> {
        self.gpus.first()
    }

    pub fn best_gpu_for_vendor(&self, vendor: GpuVendor) -> Option<&GpuDevice> {
        self.gpus.iter().find(|gpu| gpu.vendor == vendor)
    }

    pub fn summary_line(&self) -> String {
        match self.best_gpu() {
            Some(gpu) => format!(
                "{} CPU threads   ·   {}",
                self.cpu_threads,
                gpu.short_label()
            ),
            None => format!("{} CPU threads   ·   No hardware GPU", self.cpu_threads),
        }
    }

    /// Whether `backend` can run on a GPU in this build AND on this machine.
    pub fn speech_gpu_availability(&self, backend: BackendType) -> GpuAvailability {
        if !speechcore::backend_has_gpu_support(backend) {
            return GpuAvailability::Unavailable(format!(
                "This build runs {} on the CPU (no GPU provider compiled in).",
                backend_label(backend)
            ));
        }
        match backend {
            BackendType::WhisperCpp => match self.best_gpu() {
                Some(gpu) => GpuAvailability::Available {
                    device_summary: gpu.short_label(),
                },
                None => GpuAvailability::Unavailable(
                    "No hardware Vulkan GPU detected on this machine.".into(),
                ),
            },
            BackendType::Parakeet
            | BackendType::Granite
            | BackendType::Moonshine
            | BackendType::Nemotron => {
                if cfg!(any(feature = "ort-cuda", feature = "ort-tensorrt")) {
                    match self.best_gpu_for_vendor(GpuVendor::Nvidia) {
                        Some(gpu) => GpuAvailability::Available {
                            device_summary: gpu.short_label(),
                        },
                        None => GpuAvailability::Unavailable(format!(
                            "{} GPU acceleration needs an NVIDIA GPU (CUDA) in this build.",
                            backend_label(backend)
                        )),
                    }
                } else {
                    match self.best_gpu() {
                        Some(gpu) => GpuAvailability::Available {
                            device_summary: gpu.short_label(),
                        },
                        None => GpuAvailability::Unavailable(
                            "No compatible hardware GPU detected on this machine.".into(),
                        ),
                    }
                }
            }
            BackendType::CTranslate2 | BackendType::TinyAsr => {
                GpuAvailability::Unavailable(format!(
                    "This build runs {} on the CPU (no GPU provider compiled in).",
                    backend_label(backend)
                ))
            }
        }
    }

    /// Whether Magic Mode (`llama.cpp` Vulkan) can run on a hardware GPU on this machine.
    pub fn magic_gpu_availability(&self) -> GpuAvailability {
        if !crate::enhancement::COMPILED {
            return GpuAvailability::Unavailable(
                "Magic Mode is not included in this build.".into(),
            );
        }
        match self.best_gpu() {
            Some(gpu) => GpuAvailability::Available {
                device_summary: gpu.short_label(),
            },
            None => GpuAvailability::Unavailable(
                "No hardware Vulkan GPU detected on this machine.".into(),
            ),
        }
    }

    /// Computes recommended Speech + Magic Mode GPU placement and a plain notice.
    pub fn plan_gpu(
        &self,
        speech_backend: BackendType,
        speech_model: &str,
        speech_quant: QuantizationLevel,
    ) -> GpuPlan {
        let speech_avail = self.speech_gpu_availability(speech_backend);
        let magic_avail = self.magic_gpu_availability();
        let speech_est = speech_vram_estimate_bytes(speech_backend, speech_model, speech_quant);
        let magic_est = MAGIC_VRAM_ESTIMATE_BYTES;

        let Some(gpu) = self.best_gpu() else {
            return GpuPlan {
                speech_gpu: false,
                magic_gpu: false,
                vram_tight: false,
                notice: if crate::enhancement::COMPILED {
                    "No hardware GPU detected. Speech and Magic Mode run on the CPU.".into()
                } else {
                    "No hardware GPU detected. Speech runs on the CPU.".into()
                },
            };
        };

        let usable = gpu.usable_memory_bytes;
        let gpu_label = gpu.short_label();
        // If memory reporting returned 0 (unusual driver), treat as unknown and allow GPU.
        let fits = |needed: u64| usable == 0 || usable >= needed;

        match (speech_avail.is_available(), magic_avail.is_available()) {
            (true, true) => {
                if fits(speech_est + magic_est + GPU_HEADROOM_BYTES) {
                    GpuPlan {
                        speech_gpu: true,
                        magic_gpu: true,
                        vram_tight: false,
                        notice: format!("Both Speech and Magic Mode fit on {gpu_label}."),
                    }
                } else if fits(speech_est + GPU_HEADROOM_BYTES) {
                    GpuPlan {
                        speech_gpu: true,
                        magic_gpu: false,
                        vram_tight: true,
                        notice: format!(
                            "{gpu_label} cannot fit both models at once. Speech uses GPU; Magic Mode defaults to CPU."
                        ),
                    }
                } else {
                    GpuPlan {
                        speech_gpu: false,
                        magic_gpu: false,
                        vram_tight: true,
                        notice: format!(
                            "{gpu_label} has limited memory for GPU models. Both default to CPU."
                        ),
                    }
                }
            }
            (false, true) => {
                if fits(magic_est + GPU_HEADROOM_BYTES) {
                    GpuPlan {
                        speech_gpu: false,
                        magic_gpu: true,
                        vram_tight: false,
                        notice: format!(
                            "Speech runs on CPU (no GPU provider in this build). Magic Mode runs on {gpu_label}."
                        ),
                    }
                } else {
                    GpuPlan {
                        speech_gpu: false,
                        magic_gpu: false,
                        vram_tight: true,
                        notice: format!(
                            "Speech runs on CPU. {gpu_label} needs ~4.5 GB for Magic Mode on GPU, so Magic Mode defaults to CPU."
                        ),
                    }
                }
            }
            (true, false) => {
                let speech_gpu = fits(speech_est + GPU_HEADROOM_BYTES);
                GpuPlan {
                    speech_gpu,
                    magic_gpu: false,
                    vram_tight: !speech_gpu,
                    notice: match (speech_gpu, crate::enhancement::COMPILED) {
                        (true, true) => {
                            format!("Speech runs on {gpu_label}. Magic Mode runs on CPU.")
                        }
                        (true, false) => format!("Speech runs on {gpu_label}."),
                        (false, true) => format!(
                            "{gpu_label} has limited memory. Speech and Magic Mode run on CPU."
                        ),
                        (false, false) => {
                            format!("{gpu_label} has limited memory. Speech runs on CPU.")
                        }
                    },
                }
            }
            (false, false) => GpuPlan {
                speech_gpu: false,
                magic_gpu: false,
                vram_tight: false,
                notice: if crate::enhancement::COMPILED {
                    "Speech and Magic Mode run on the CPU.".into()
                } else {
                    "Speech runs on the CPU.".into()
                },
            },
        }
    }

    /// Returns a warning if the user enabled GPU for models whose estimated VRAM
    /// exceeds the detected GPU's usable memory budget.
    pub fn vram_warning(&self, config: &AppConfig) -> Option<String> {
        let gpu = self.best_gpu()?;
        if gpu.usable_memory_bytes == 0 {
            return None;
        }
        let speech_on_gpu = config.backend_config.gpu_enabled
            && self
                .speech_gpu_availability(config.backend_config.backend)
                .is_available();
        let magic_on_gpu = config.enhancement_config.enabled
            && config.enhancement_config.gpu_enabled
            && self.magic_gpu_availability().is_available();

        let speech_est = if speech_on_gpu {
            speech_vram_estimate_bytes(
                config.backend_config.backend,
                &config.general_config.model,
                config.backend_config.quantization_level,
            )
        } else {
            0
        };
        let magic_est = if magic_on_gpu {
            MAGIC_VRAM_ESTIMATE_BYTES
        } else {
            0
        };
        let total_needed = speech_est + magic_est + GPU_HEADROOM_BYTES;
        if (speech_on_gpu || magic_on_gpu) && gpu.usable_memory_bytes < total_needed {
            let need_str = format_gib(speech_est + magic_est);
            if speech_on_gpu && magic_on_gpu {
                Some(format!(
                    "{} may not fit both Speech and Magic Mode (~{need_str} plus desktop headroom). Turn off GPU for one model if loads fall back to CPU.",
                    gpu.short_label()
                ))
            } else {
                Some(format!(
                    "{} is tight for this GPU model (~{need_str} plus desktop headroom). Sonori falls back to CPU if GPU memory runs out.",
                    gpu.short_label()
                ))
            }
        } else {
            None
        }
    }
}

pub fn speech_vram_estimate_bytes(
    backend: BackendType,
    model: &str,
    quant: QuantizationLevel,
) -> u64 {
    let mb = |m: u64| m * 1024 * 1024;
    match backend {
        BackendType::WhisperCpp => {
            let m = model.to_ascii_lowercase();
            if m.starts_with("tiny") {
                mb(400)
            } else if m.starts_with("base") {
                mb(500)
            } else if m.starts_with("small") {
                mb(700)
            } else if m.starts_with("medium") {
                match quant {
                    QuantizationLevel::High => mb(2400),
                    QuantizationLevel::Low => mb(1100),
                    QuantizationLevel::Medium => mb(1500),
                }
            } else {
                match quant {
                    QuantizationLevel::High => mb(2500),
                    QuantizationLevel::Low => mb(1300),
                    QuantizationLevel::Medium => mb(1700),
                }
            }
        }
        BackendType::Parakeet => mb(1500),
        BackendType::Granite => mb(1200),
        BackendType::Nemotron => mb(1100),
        BackendType::Moonshine => match quant {
            QuantizationLevel::High => mb(1100),
            QuantizationLevel::Medium | QuantizationLevel::Low => mb(600),
        },
        BackendType::CTranslate2 => mb(1500),
        BackendType::TinyAsr => 0,
    }
}

pub fn format_gib(bytes: u64) -> String {
    let gib = bytes as f64 / GIB as f64;
    if gib >= 10.0 {
        format!("{gib:.0} GB")
    } else {
        format!("{gib:.1} GB")
    }
}

fn backend_label(backend: BackendType) -> &'static str {
    match backend {
        BackendType::WhisperCpp => "Whisper.cpp",
        BackendType::Parakeet => "Parakeet",
        BackendType::Granite => "Granite",
        BackendType::Moonshine => "Moonshine",
        BackendType::Nemotron => "Nemotron",
        BackendType::CTranslate2 => "CTranslate2",
        BackendType::TinyAsr => "TinyASR",
    }
}

fn detect_vendor(name: &str) -> GpuVendor {
    let lower = name.to_ascii_lowercase();
    if lower.contains("nvidia")
        || lower.contains("geforce")
        || lower.contains("quadro")
        || lower.contains("rtx")
        || lower.contains("gtx")
        || lower.contains("tesla")
    {
        GpuVendor::Nvidia
    } else if lower.contains("amd")
        || lower.contains("radeon")
        || lower.contains("ryzen")
        || lower.contains("instinct")
    {
        GpuVendor::Amd
    } else if lower.contains("intel")
        || lower.contains("arc")
        || lower.contains("iris")
        || lower.contains("uhd")
    {
        GpuVendor::Intel
    } else {
        GpuVendor::Other
    }
}

fn is_software_device(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("llvmpipe")
        || lower.contains("lavapipe")
        || lower.contains("swiftshader")
        || lower.contains("softpipe")
}

fn read_system_ram_bytes() -> u64 {
    let Ok(contents) = std::fs::read_to_string("/proc/meminfo") else {
        return 0;
    };
    for line in contents.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            if let Some(kb) = rest
                .split_whitespace()
                .next()
                .and_then(|v| v.parse::<u64>().ok())
            {
                return kb * 1024;
            }
        }
    }
    0
}

#[cfg(feature = "magic-mode")]
fn detect_gpus(system_ram_bytes: u64) -> Vec<GpuDevice> {
    let mut gpus = Vec::new();
    for dev in list_llama_ggml_backend_devices() {
        let kind = match dev.device_type {
            LlamaBackendDeviceType::Gpu => GpuKind::Discrete,
            LlamaBackendDeviceType::IntegratedGpu => GpuKind::Integrated,
            _ => continue,
        };
        if dev.backend.eq_ignore_ascii_case("CPU") {
            continue;
        }
        let name = if dev.description.trim().is_empty() {
            dev.name.trim().to_string()
        } else {
            dev.description.trim().to_string()
        };
        if is_software_device(&name) {
            continue;
        }
        let vram_total_bytes = dev.memory_total as u64;
        let vram_free_bytes = dev.memory_free as u64;
        // On Linux integrated GPUs, ggml-vulkan sums VRAM + GTT, which can approach
        // total RAM; keep at least 25% of RAM free for the OS.
        let usable_memory_bytes = match kind {
            GpuKind::Discrete => vram_total_bytes,
            GpuKind::Integrated if system_ram_bytes > 0 && vram_total_bytes > 0 => {
                vram_total_bytes.min((system_ram_bytes * 3) / 4)
            }
            GpuKind::Integrated if system_ram_bytes > 0 => system_ram_bytes / 2,
            GpuKind::Integrated => vram_total_bytes,
        };
        gpus.push(GpuDevice {
            vendor: detect_vendor(&name),
            name,
            backend: dev.backend,
            kind,
            vram_total_bytes,
            vram_free_bytes,
            usable_memory_bytes,
        });
    }
    gpus
}

#[cfg(not(feature = "magic-mode"))]
fn detect_gpus(system_ram_bytes: u64) -> Vec<GpuDevice> {
    let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
        backends: wgpu::Backends::VULKAN,
        ..Default::default()
    });
    let mut gpus = Vec::new();
    for adapter in instance.enumerate_adapters(wgpu::Backends::VULKAN) {
        let info = adapter.get_info();
        let kind = match info.device_type {
            wgpu::DeviceType::DiscreteGpu => GpuKind::Discrete,
            wgpu::DeviceType::IntegratedGpu => GpuKind::Integrated,
            _ => continue,
        };
        let name = info.name.trim().to_string();
        if name.is_empty() || is_software_device(&name) {
            continue;
        }
        let vendor = match info.vendor {
            0x10de => GpuVendor::Nvidia,
            0x1002 => GpuVendor::Amd,
            0x8086 => GpuVendor::Intel,
            _ => detect_vendor(&name),
        };
        let usable_memory_bytes = match kind {
            GpuKind::Discrete => 0,
            GpuKind::Integrated => system_ram_bytes / 2,
        };
        gpus.push(GpuDevice {
            vendor,
            name,
            backend: "Vulkan".to_string(),
            kind,
            vram_total_bytes: 0,
            vram_free_bytes: 0,
            usable_memory_bytes,
        });
    }
    gpus
}

fn detect_hardware() -> HardwareInfo {
    let cpu_threads = num_cpus::get();
    let system_ram_bytes = read_system_ram_bytes();
    let mut gpus = detect_gpus(system_ram_bytes);

    // Prefer discrete GPUs first, then largest usable memory budget.
    gpus.sort_by(|a, b| {
        let rank = |k: GpuKind| match k {
            GpuKind::Discrete => 0u8,
            GpuKind::Integrated => 1u8,
        };
        rank(a.kind)
            .cmp(&rank(b.kind))
            .then_with(|| b.usable_memory_bytes.cmp(&a.usable_memory_bytes))
    });

    HardwareInfo {
        cpu_threads,
        system_ram_bytes,
        gpus,
    }
}
