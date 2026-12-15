#[cfg(feature = "magic-mode")]
mod llama_model;

#[cfg(feature = "magic-mode")]
pub use llama_model::{LlamaCppModel, LlamaOptions};

/// Whether this binary includes the llama.cpp Magic Mode engine.
pub const COMPILED: bool = cfg!(feature = "magic-mode");

use crate::config::{AppConfig, EnhancementConfig};
#[cfg(feature = "magic-mode")]
use futures_util::StreamExt;
use parking_lot::Mutex;
use std::fmt;
use std::path::Path;
#[cfg(feature = "magic-mode")]
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
#[cfg(feature = "magic-mode")]
use tokio::io::AsyncWriteExt;

#[derive(Debug)]
pub enum EnhancementError {
    ModelNotAvailable(String),
    TokenizerError(String),
    InferenceError(String),
    IoError(std::io::Error),
}

impl fmt::Display for EnhancementError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ModelNotAvailable(msg) => write!(f, "Model not available: {}", msg),
            Self::TokenizerError(msg) => write!(f, "Tokenizer error: {}", msg),
            Self::InferenceError(msg) => write!(f, "Inference error: {}", msg),
            Self::IoError(e) => write!(f, "IO error: {}", e),
        }
    }
}

impl std::error::Error for EnhancementError {}

impl From<std::io::Error> for EnhancementError {
    fn from(e: std::io::Error) -> Self {
        Self::IoError(e)
    }
}

pub struct MagicModeEnhancer {
    config: EnhancementConfig,
    protected_terms: Vec<String>,
    gpu_enabled: AtomicBool,
    #[cfg(feature = "magic-mode")]
    threads: usize,
    enabled: Arc<AtomicBool>,
    model: Mutex<Option<Box<dyn EnhancementModel>>>,
    cancel: tokio::sync::Notify,
}

impl MagicModeEnhancer {
    pub fn new(app: &AppConfig, enabled: Arc<AtomicBool>) -> Self {
        let vocabulary = app
            .whisper_cpp_options
            .initial_prompt
            .as_deref()
            .unwrap_or("")
            .split(',');
        let protected_terms = vocabulary
            .chain(
                app.post_process_config
                    .replacements
                    .values()
                    .map(String::as_str),
            )
            .map(str::trim)
            .filter(|term| !term.is_empty())
            .map(str::to_owned)
            .collect();
        Self {
            config: app.enhancement_config.clone(),
            protected_terms,
            gpu_enabled: AtomicBool::new(app.enhancement_config.gpu_enabled),
            #[cfg(feature = "magic-mode")]
            threads: app.backend_config.threads,
            enabled,
            model: Mutex::new(None),
            cancel: tokio::sync::Notify::new(),
        }
    }

    /// Readiness is distinct from the user's toggle while the model loads.
    pub fn state(&self) -> &'static str {
        if !COMPILED {
            "unavailable"
        } else if self.config.model().is_none() {
            "not configured"
        } else if !self.enabled.load(Ordering::Acquire) {
            "off"
        } else if self.model.try_lock().is_some_and(|slot| slot.is_some()) {
            "ready"
        } else {
            "loading"
        }
    }

    /// Called off the delivery queue. A disabled session cancels pending replies.
    pub fn refresh(&self) -> Result<(), EnhancementError> {
        if !self.enabled.load(Ordering::Acquire) {
            self.cancel.notify_waiters();
        }
        let mut slot = self.model.lock();
        if !self.enabled.load(Ordering::Acquire) {
            *slot = None;
        } else if slot.is_none() {
            let model = self.load()?;
            if self.enabled.load(Ordering::Acquire) {
                *slot = Some(model);
            }
        }
        Ok(())
    }

    /// Updates GPU preference for Magic Mode and reloads the model if it is active.
    pub fn set_gpu_enabled(&self, gpu: bool) -> Result<(), EnhancementError> {
        if self.gpu_enabled.swap(gpu, Ordering::AcqRel) == gpu {
            return Ok(());
        }
        self.cancel.notify_waiters();
        let mut slot = self.model.lock();
        *slot = None;
        if self.enabled.load(Ordering::Acquire) {
            let model = self.load()?;
            if self.enabled.load(Ordering::Acquire) {
                *slot = Some(model);
            }
        }
        Ok(())
    }

    #[cfg(feature = "magic-mode")]
    fn load(&self) -> Result<Box<dyn EnhancementModel>, EnhancementError> {
        let model = self.config.model().ok_or_else(|| {
            EnhancementError::ModelNotAvailable(
                "Set enhancement_config.model in config.toml".into(),
            )
        })?;
        let path = if Path::new(model).is_absolute() {
            PathBuf::from(model)
        } else {
            download_enhancement_gguf_blocking(model)?
        };
        if !is_model_available(&path) {
            return Err(EnhancementError::ModelNotAvailable(format!(
                "Missing GGUF file {}",
                path.display()
            )));
        }
        let warmup_prompt = self
            .config
            .system_prompt
            .as_deref()
            .unwrap_or(crate::config::DEFAULT_ENHANCEMENT_SYSTEM_PROMPT)
            .to_string();
        let opts = LlamaOptions {
            max_tokens: self.config.max_tokens,
            gpu_enabled: self.gpu_enabled.load(Ordering::Acquire),
            threads: self.threads,
            warmup_system_prompt: Some(warmup_prompt),
            ..LlamaOptions::default()
        };
        Ok(Box::new(LlamaCppModel::from_file_with_config(&path, opts)?))
    }

    #[cfg(not(feature = "magic-mode"))]
    fn load(&self) -> Result<Box<dyn EnhancementModel>, EnhancementError> {
        Err(EnhancementError::ModelNotAvailable(
            "Magic Mode is not included in this build".into(),
        ))
    }

    /// Keep the caller's original until the entire rewrite passes validation.
    pub async fn enhance(&self, text: &mut String) -> anyhow::Result<()> {
        let cancelled = self.cancel.notified();
        if !self.enabled.load(Ordering::Acquire) || text.trim().is_empty() {
            return Ok(());
        }
        let reply = {
            let Some(slot) = self.model.try_lock() else {
                anyhow::bail!("Model is loading");
            };
            let model = slot
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("Model is not ready"))?;
            model.submit(text, self.config.system_prompt.as_deref())?
        };
        // Dropping the receiver tells the worker to stop at the next token.
        let result = tokio::select! {
            biased;
            _ = cancelled => return Ok(()),
            _ = tokio::time::sleep(std::time::Duration::from_secs(10)) => anyhow::bail!("Rewrite timed out"),
            result = reply => result.map_err(|_| anyhow::anyhow!("Worker stopped"))??,
        };
        if !self.enabled.load(Ordering::Acquire) {
            return Ok(());
        }
        validate_rewrite(text, &result, &self.protected_terms)?;
        *text = result;
        Ok(())
    }
}

fn validate_rewrite(input: &str, output: &str, protected_terms: &[String]) -> anyhow::Result<()> {
    anyhow::ensure!(
        !output.contains("<|")
            && !output.contains("<think>")
            && !output.contains("\"tool_calls\"")
            && !output.contains("<tool_call>"),
        "Unexpected model markup"
    );
    let words = input.split_whitespace().count();
    let rewritten = output.split_whitespace().count();
    anyhow::ensure!(
        rewritten > 0 && rewritten <= words * 2 + 4 && rewritten * 2 >= words,
        "Unexpected rewrite length"
    );

    let protected = |text: &str| {
        text.split_whitespace()
            .map(|w| {
                w.trim_start_matches(['"', '“', '('])
                    .trim_end_matches(['"', '”', ')', ',', '.', '!', '?', ';', ':'])
            })
            .filter(|w| {
                w.contains(char::is_numeric)
                    || w.contains(['/', '\\', '_', '@'])
                    || w.contains("::")
                    || w.starts_with("--")
                    || w.contains('.')
            })
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    anyhow::ensure!(
        protected(input) == protected(output),
        "Number or identifier changed"
    );
    let negations = |text: &str| {
        text.split_whitespace()
            .filter(|w| {
                let word = w.trim_matches(|c: char| !c.is_alphabetic()).to_lowercase();
                matches!(
                    word.as_str(),
                    "not" | "never" | "without" | "neither" | "nor"
                ) || word.ends_with("n't")
                    || word.ends_with("n’t")
            })
            .count()
    };
    anyhow::ensure!(negations(input) == negations(output), "Negation changed");
    for term in protected_terms {
        if input.contains(term) {
            anyhow::ensure!(
                input.matches(term).count() == output.matches(term).count(),
                "Dictionary term changed"
            );
        }
    }
    Ok(())
}

/// Dropping the reply cancels the rewrite.
pub type RewriteReply = tokio::sync::oneshot::Receiver<Result<String, EnhancementError>>;

pub trait EnhancementModel: Send + Sync {
    fn submit(
        &self,
        transcription: &str,
        system_prompt: Option<&str>,
    ) -> Result<RewriteReply, EnhancementError>;

    /// Enhance a transcription, optionally with a custom system prompt
    fn enhance(
        &self,
        transcription: &str,
        system_prompt: Option<&str>,
    ) -> Result<String, EnhancementError> {
        pollster::block_on(self.submit(transcription, system_prompt)?)
            .map_err(|_| EnhancementError::InferenceError("Worker dropped reply".into()))?
    }

    /// Get the model's name/identifier
    fn name(&self) -> &str;
}

/// Check if model files are available at the given path
#[cfg(feature = "magic-mode")]
pub fn is_model_available(model_path: impl AsRef<Path>) -> bool {
    LlamaCppModel::is_available(&model_path)
}

#[cfg(not(feature = "magic-mode"))]
pub fn is_model_available(_model_path: impl AsRef<Path>) -> bool {
    false
}

/// Load a model from the given path
#[cfg(feature = "magic-mode")]
pub fn load_model(
    model_path: impl AsRef<Path>,
) -> Result<Box<dyn EnhancementModel>, EnhancementError> {
    Ok(Box::new(LlamaCppModel::from_file(model_path)?))
}

#[cfg(not(feature = "magic-mode"))]
pub fn load_model(
    _model_path: impl AsRef<Path>,
) -> Result<Box<dyn EnhancementModel>, EnhancementError> {
    Err(EnhancementError::ModelNotAvailable(
        "Magic Mode is not included in this build".into(),
    ))
}

#[cfg(feature = "magic-mode")]
fn enhancement_model_dir() -> Result<PathBuf, EnhancementError> {
    let model_dir = if let Ok(path) = std::env::var("SONORI_ENHANCEMENT_MODEL_DIR") {
        PathBuf::from(path)
    } else if let Some(cache_home) = std::env::var_os("XDG_CACHE_HOME") {
        PathBuf::from(cache_home)
            .join("sonori")
            .join("models")
            .join("enhancement")
    } else if let Some(home) = std::env::var_os("HOME") {
        PathBuf::from(home)
            .join(".cache")
            .join("sonori")
            .join("models")
            .join("enhancement")
    } else {
        PathBuf::from("enhancement")
    };

    std::fs::create_dir_all(&model_dir)?;
    Ok(model_dir)
}

#[cfg(feature = "magic-mode")]
fn download_enhancement_gguf_blocking(model: &str) -> Result<PathBuf, EnhancementError> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(EnhancementError::IoError)?;
    runtime.block_on(download_enhancement_gguf(model))
}

#[cfg(feature = "magic-mode")]
async fn download_enhancement_gguf(model: &str) -> Result<PathBuf, EnhancementError> {
    // Legacy caches used just the filename. Keep explicit local filenames usable.
    let dir = enhancement_model_dir()?;
    let parts: Vec<_> = model.split('/').collect();
    if !model.ends_with(".gguf")
        || parts
            .iter()
            .any(|p| p.is_empty() || matches!(*p, "." | ".."))
    {
        return Err(EnhancementError::ModelNotAvailable(
            "Expected owner/repo/filename.gguf or a local GGUF path".into(),
        ));
    }
    let output_path = dir.join(model);
    if output_path.is_file() || parts.len() == 1 {
        return Ok(output_path);
    }
    if parts.len() < 3 {
        return Err(EnhancementError::ModelNotAvailable(
            "Expected owner/repo/filename.gguf".into(),
        ));
    }
    // Earlier releases cached downloads by filename alone.
    let legacy = dir.join(parts.last().expect("nonempty model path"));
    if legacy.is_file() {
        return Ok(legacy);
    }
    let repo = format!("{}/{}", parts[0], parts[1]);
    let filename = parts[2..].join("/");
    tokio::fs::create_dir_all(output_path.parent().expect("model is inside cache")).await?;

    let url = format!("https://huggingface.co/{repo}/resolve/main/{filename}");
    println!("Downloading Sonori Magic Mode model from: {url}");

    let client = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(15))
        .read_timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(|e| EnhancementError::InferenceError(format!("HTTP client failed: {e}")))?;
    let response = client
        .get(&url)
        .send()
        .await
        .map_err(|e| EnhancementError::InferenceError(format!("download request failed: {e}")))?
        .error_for_status()
        .map_err(|e| EnhancementError::InferenceError(format!("download failed: {e}")))?;

    // Download beside the target and rename at the end, so an interrupted
    // download never looks like a complete model.
    let partial_path = output_path.with_extension("gguf.part");
    let mut file = tokio::fs::File::create(&partial_path)
        .await
        .map_err(EnhancementError::IoError)?;
    let mut stream = response.bytes_stream();

    while let Some(chunk) = stream.next().await {
        let chunk =
            chunk.map_err(|e| EnhancementError::InferenceError(format!("download failed: {e}")))?;
        file.write_all(&chunk)
            .await
            .map_err(EnhancementError::IoError)?;
    }
    file.flush().await.map_err(EnhancementError::IoError)?;
    drop(file);
    tokio::fs::rename(&partial_path, &output_path)
        .await
        .map_err(EnhancementError::IoError)?;

    Ok(output_path)
}
