use super::EnhancementError;
use llama_cpp_2::context::params::LlamaContextParams;
use llama_cpp_2::llama_backend::LlamaBackend;
use llama_cpp_2::llama_batch::LlamaBatch;
use llama_cpp_2::model::params::LlamaModelParams;
use llama_cpp_2::model::LlamaModel;
use llama_cpp_2::sampling::LlamaSampler;
use parking_lot::Mutex;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::Instant;

const DEFAULT_MAX_TOKENS: usize = 64;
const DEFAULT_CONTEXT_SIZE: u32 = 2048;

/// System prompt for transforming transcriptions into clear prompts
const SYSTEM_PROMPT: &str = r#"You are a helpful assistant that transforms raw speech transcriptions into clear, well-structured text.
Fix grammar, remove filler words (um, uh, like), and preserve the original intent.
Output ONLY the improved text, nothing else."#;

#[derive(Debug, Clone, Copy)]
pub struct LlamaOptions {
    pub max_tokens: usize,
    pub context_size: u32,
    pub gpu_enabled: bool,
    pub threads: usize,
}

impl Default for LlamaOptions {
    fn default() -> Self {
        Self {
            max_tokens: DEFAULT_MAX_TOKENS,
            context_size: DEFAULT_CONTEXT_SIZE,
            gpu_enabled: true,
            threads: 0,
        }
    }
}

struct WorkerRequest {
    transcription: String,
    system_prompt: String,
    reply: mpsc::SyncSender<Result<String, EnhancementError>>,
}

/// Owns a llama.cpp worker thread so one context and KV cache stay warm across calls.
pub struct LlamaCppModel {
    req_tx: Mutex<Option<mpsc::Sender<WorkerRequest>>>,
    worker: Option<JoinHandle<()>>,
}

impl Drop for LlamaCppModel {
    fn drop(&mut self) {
        // Close the channel and join synchronously so LlamaBackend frees before any reload.
        self.req_tx.lock().take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl LlamaCppModel {
    pub fn from_file(model_path: impl AsRef<Path>) -> Result<Self, EnhancementError> {
        Self::from_file_with_config(model_path, LlamaOptions::default())
    }

    pub fn from_file_with_options(
        model_path: impl AsRef<Path>,
        max_tokens: usize,
        context_size: u32,
    ) -> Result<Self, EnhancementError> {
        Self::from_file_with_config(
            model_path,
            LlamaOptions {
                max_tokens,
                context_size,
                ..LlamaOptions::default()
            },
        )
    }

    pub fn from_file_with_config(
        model_path: impl AsRef<Path>,
        options: LlamaOptions,
    ) -> Result<Self, EnhancementError> {
        let path = model_path.as_ref().to_path_buf();
        if !path.exists() {
            return Err(EnhancementError::ModelNotAvailable(format!(
                "GGUF model not found: {}",
                path.display()
            )));
        }

        let (req_tx, req_rx) = mpsc::channel::<WorkerRequest>();
        let (init_tx, init_rx) = mpsc::sync_channel::<Result<(), EnhancementError>>(1);

        let worker = std::thread::Builder::new()
            .name("llama-worker".to_string())
            .spawn(move || run_worker(path, options, init_tx, req_rx))
            .map_err(EnhancementError::IoError)?;

        match init_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                req_tx: Mutex::new(Some(req_tx)),
                worker: Some(worker),
            }),
            Ok(Err(e)) => {
                let _ = worker.join();
                Err(e)
            }
            Err(_) => {
                let _ = worker.join();
                Err(EnhancementError::InferenceError(
                    "llama worker exited during initialization".into(),
                ))
            }
        }
    }

    /// Check if a GGUF model file exists at the given path
    pub fn is_available(model_path: impl AsRef<Path>) -> bool {
        let path = model_path.as_ref();
        path.exists() && path.extension().is_some_and(|ext| ext == "gguf")
    }

    /// Enhance a transcription by transforming it into a clear prompt
    pub fn enhance(
        &self,
        transcription: &str,
        system_prompt: Option<&str>,
    ) -> Result<String, EnhancementError> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        let request = WorkerRequest {
            transcription: transcription.to_string(),
            system_prompt: system_prompt.unwrap_or(SYSTEM_PROMPT).to_string(),
            reply: reply_tx,
        };
        {
            let guard = self.req_tx.lock();
            let Some(tx) = guard.as_ref() else {
                return Err(EnhancementError::InferenceError(
                    "llama worker is closed".into(),
                ));
            };
            tx.send(request)
                .map_err(|_| EnhancementError::InferenceError("llama worker stopped".into()))?;
        }
        reply_rx
            .recv()
            .map_err(|_| EnhancementError::InferenceError("llama worker dropped reply".into()))?
    }
}

fn run_worker(
    path: PathBuf,
    options: LlamaOptions,
    init_tx: mpsc::SyncSender<Result<(), EnhancementError>>,
    req_rx: mpsc::Receiver<WorkerRequest>,
) {
    let backend = match LlamaBackend::init() {
        Ok(backend) => backend,
        Err(e) => {
            let _ = init_tx.send(Err(EnhancementError::InferenceError(format!(
                "Failed to initialize llama backend: {:?}",
                e
            ))));
            return;
        }
    };

    // LlamaModelParams::default() sets n_gpu_layers to -1 (all GPU layers).
    // Set 0 explicitly for CPU-only configs, and fall back to CPU if GPU load fails.
    let want_gpu = options.gpu_enabled && backend.supports_gpu_offload();
    let (model, using_gpu) = if want_gpu {
        let gpu_params = LlamaModelParams::default();
        match LlamaModel::load_from_file(&backend, &path, &gpu_params) {
            Ok(model) => (model, true),
            Err(gpu_err) => {
                eprintln!(
                    "GPU load failed for GGUF model ({:?}); falling back to CPU",
                    gpu_err
                );
                let cpu_params = LlamaModelParams::default().with_n_gpu_layers(0);
                match LlamaModel::load_from_file(&backend, &path, &cpu_params) {
                    Ok(model) => (model, false),
                    Err(e) => {
                        let _ = init_tx.send(Err(EnhancementError::InferenceError(format!(
                            "Failed to load GGUF model: {:?}",
                            e
                        ))));
                        return;
                    }
                }
            }
        }
    } else {
        let cpu_params = LlamaModelParams::default().with_n_gpu_layers(0);
        match LlamaModel::load_from_file(&backend, &path, &cpu_params) {
            Ok(model) => (model, false),
            Err(e) => {
                let _ = init_tx.send(Err(EnhancementError::InferenceError(format!(
                    "Failed to load GGUF model: {:?}",
                    e
                ))));
                return;
            }
        }
    };

    let threads = if options.threads > 0 {
        options.threads
    } else {
        std::thread::available_parallelism()
            .map_or(4, |n| n.get())
            .min(8)
    };
    let n_threads = i32::try_from(threads).unwrap_or(4).max(1);
    let context_size = options.context_size.max(64);
    let ctx_params = LlamaContextParams::default()
        .with_n_ctx(NonZeroU32::new(context_size))
        .with_n_batch(context_size)
        .with_n_threads(n_threads)
        .with_n_threads_batch(n_threads)
        .with_offload_kqv(using_gpu)
        .with_op_offload(using_gpu);

    let mut ctx = match model.new_context(&backend, ctx_params) {
        Ok(ctx) => ctx,
        Err(e) => {
            let _ = init_tx.send(Err(EnhancementError::InferenceError(format!(
                "Failed to create context: {:?}",
                e
            ))));
            return;
        }
    };

    let mode = if using_gpu { "GPU mode" } else { "CPU mode" };
    println!(
        "Loaded GGUF model from {} ({}, {} threads)",
        path.display(),
        mode,
        n_threads
    );

    if init_tx.send(Ok(())).is_err() {
        return;
    }

    let mut batch = LlamaBatch::new(context_size as usize, 1);
    let mut cached_sys_prompt: Option<String> = None;
    let mut cached_sys_len: usize = 0;
    let mut piece_buf: Vec<u8> = Vec::with_capacity(64);
    let mut output_bytes: Vec<u8> = Vec::with_capacity(512);

    while let Ok(req) = req_rx.recv() {
        let result = run_inference(
            &model,
            &mut ctx,
            &mut batch,
            context_size,
            options.max_tokens,
            &req.transcription,
            &req.system_prompt,
            &mut cached_sys_prompt,
            &mut cached_sys_len,
            &mut piece_buf,
            &mut output_bytes,
        );
        let _ = req.reply.send(result);
    }
}

fn run_inference(
    model: &LlamaModel,
    ctx: &mut llama_cpp_2::context::LlamaContext<'_>,
    batch: &mut LlamaBatch<'_>,
    context_size: u32,
    max_tokens: usize,
    transcription: &str,
    sys_prompt: &str,
    cached_sys_prompt: &mut Option<String>,
    cached_sys_len: &mut usize,
    piece_buf: &mut Vec<u8>,
    output_bytes: &mut Vec<u8>,
) -> Result<String, EnhancementError> {
    let start = Instant::now();
    let vocab = model.vocab();

    let suffix = format!(
        "<|im_start|>user\n{}<|im_end|>\n<|im_start|>assistant\n",
        transcription
    );
    let suffix_tokens = vocab.tokenize(suffix.as_bytes(), false, true);
    if suffix_tokens.is_empty() {
        return Err(EnhancementError::InferenceError(
            "Prompt produced no tokens".into(),
        ));
    }

    // Reuse cached system-prompt KV entries when the prompt matches and partial eviction works.
    let reused_prefix = cached_sys_prompt.as_deref() == Some(sys_prompt)
        && *cached_sys_len > 0
        && matches!(
            ctx.clear_kv_cache_seq(Some(0), Some(*cached_sys_len as u32), None),
            Ok(true)
        );

    let (prompt_len, prefill_count) = if reused_prefix {
        let prompt_len = *cached_sys_len + suffix_tokens.len();
        if prompt_len >= context_size as usize {
            return Err(EnhancementError::InferenceError(
                "Prompt exceeds model context size".into(),
            ));
        }
        batch.clear();
        let last_index = suffix_tokens.len() - 1;
        for (i, token) in suffix_tokens.iter().enumerate() {
            batch
                .add(*token, (*cached_sys_len + i) as i32, &[0], i == last_index)
                .map_err(|e| {
                    EnhancementError::InferenceError(format!(
                        "Failed to add token to batch: {:?}",
                        e
                    ))
                })?;
        }
        if let Err(e) = ctx.decode(batch) {
            ctx.clear_kv_cache();
            *cached_sys_prompt = None;
            *cached_sys_len = 0;
            return Err(EnhancementError::InferenceError(format!(
                "Failed to decode prompt: {:?}",
                e
            )));
        }
        (prompt_len, suffix_tokens.len())
    } else {
        ctx.clear_kv_cache();
        *cached_sys_prompt = None;
        *cached_sys_len = 0;

        let prefix = format!("<|im_start|>system\n{}<|im_end|>\n", sys_prompt);
        let prefix_tokens = vocab.tokenize(prefix.as_bytes(), true, true);
        let prompt_len = prefix_tokens.len() + suffix_tokens.len();
        if prompt_len >= context_size as usize {
            return Err(EnhancementError::InferenceError(
                "Prompt exceeds model context size".into(),
            ));
        }
        batch.clear();
        for (i, token) in prefix_tokens.iter().enumerate() {
            batch.add(*token, i as i32, &[0], false).map_err(|e| {
                EnhancementError::InferenceError(format!("Failed to add token to batch: {:?}", e))
            })?;
        }
        let last_index = suffix_tokens.len() - 1;
        for (i, token) in suffix_tokens.iter().enumerate() {
            batch
                .add(
                    *token,
                    (prefix_tokens.len() + i) as i32,
                    &[0],
                    i == last_index,
                )
                .map_err(|e| {
                    EnhancementError::InferenceError(format!(
                        "Failed to add token to batch: {:?}",
                        e
                    ))
                })?;
        }
        if let Err(e) = ctx.decode(batch) {
            ctx.clear_kv_cache();
            return Err(EnhancementError::InferenceError(format!(
                "Failed to decode prompt: {:?}",
                e
            )));
        }
        *cached_sys_prompt = Some(sys_prompt.to_string());
        *cached_sys_len = prefix_tokens.len();
        (prompt_len, prompt_len)
    };

    println!(
        "[LlamaCpp] Prefill ({} tokens{}): {:?}",
        prefill_count,
        if reused_prefix { ", prefix cached" } else { "" },
        start.elapsed()
    );

    // Low temperature with mild repetition penalty keeps rewrites faithful and stops loops.
    let mut sampler = LlamaSampler::chain_simple([
        LlamaSampler::penalties(vocab.n_tokens(), 64, 1.08, 0.0, 0.0),
        LlamaSampler::temp(0.2),
        LlamaSampler::top_p(0.9, 1),
        LlamaSampler::dist(42),
    ]);

    let decode_start = Instant::now();
    output_bytes.clear();
    let mut token_count: usize = 0;

    // Bound output relative to input length so short utterances cannot loop to max_tokens.
    let room = (context_size as usize).saturating_sub(prompt_len);
    let call_max_tokens = suffix_tokens
        .len()
        .saturating_mul(2)
        .saturating_add(64)
        .min(max_tokens)
        .min(room);

    let mut ended = false;
    for n_cur in (prompt_len as i32..).take(call_max_tokens) {
        let token = sampler.sample(ctx, batch.n_tokens() - 1);
        sampler.accept(token);

        if vocab.is_eog(token) {
            ended = true;
            break;
        }

        piece_buf.clear();
        vocab.token_to_piece_into(token, piece_buf, true, None);
        if piece_buf.windows(10).any(|w| w == b"<|im_end|>")
            || piece_buf.windows(13).any(|w| w == b"<|endoftext|>")
        {
            ended = true;
            break;
        }

        output_bytes.extend_from_slice(piece_buf);
        token_count += 1;

        batch.clear();
        batch.add(token, n_cur, &[0], true).map_err(|e| {
            EnhancementError::InferenceError(format!("Failed to add token: {:?}", e))
        })?;

        if let Err(e) = ctx.decode(batch) {
            ctx.clear_kv_cache();
            *cached_sys_prompt = None;
            *cached_sys_len = 0;
            return Err(EnhancementError::InferenceError(format!(
                "Failed to decode: {:?}",
                e
            )));
        }
    }

    // A cut-off rewrite would lose the end of the transcript.
    if !ended {
        return Err(EnhancementError::InferenceError(
            "the output reached the token limit".into(),
        ));
    }

    let result = String::from_utf8_lossy(output_bytes);
    let decode_elapsed = decode_start.elapsed();
    let tokens_per_sec = if decode_elapsed.as_secs_f64() > 0.0 {
        token_count as f64 / decode_elapsed.as_secs_f64()
    } else {
        0.0
    };

    println!(
        "[LlamaCpp] Decode ({} tokens): {:?} ({:.1} tok/s)",
        token_count, decode_elapsed, tokens_per_sec
    );

    Ok(result.trim().to_string())
}
