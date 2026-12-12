use super::{EnhancementError, EnhancementModel, RewriteReply};
use llama_cpp_2::context::params::LlamaContextParams;
use llama_cpp_2::context::LlamaContext;
use llama_cpp_2::llama_backend::LlamaBackend;
use llama_cpp_2::llama_batch::LlamaBatch;
use llama_cpp_2::model::params::LlamaModelParams;
use llama_cpp_2::model::{LlamaChatMessage, LlamaChatTemplate, LlamaModel};
use llama_cpp_2::sampling::LlamaSampler;
use llama_cpp_2::{LlamaStateSeqFlags, SeqState};
use parking_lot::Mutex;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::Instant;
use tokio::sync::oneshot;

const DEFAULT_MAX_TOKENS: usize = 1024;
const DEFAULT_CONTEXT_SIZE: u32 = 2048;

#[derive(Debug, Clone)]
pub struct LlamaOptions {
    pub max_tokens: usize,
    pub context_size: u32,
    pub gpu_enabled: bool,
    pub threads: usize,
    /// Optional system prompt to prefill during load so the first rewrite hits warm pipelines and cache.
    pub warmup_system_prompt: Option<String>,
}

impl Default for LlamaOptions {
    fn default() -> Self {
        Self {
            max_tokens: DEFAULT_MAX_TOKENS,
            context_size: DEFAULT_CONTEXT_SIZE,
            gpu_enabled: true,
            threads: 0,
            warmup_system_prompt: None,
        }
    }
}

struct WorkerRequest {
    transcription: String,
    system_prompt: String,
    reply: oneshot::Sender<Result<String, EnhancementError>>,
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
        path.is_file() && path.extension().is_some_and(|ext| ext == "gguf")
    }

    /// Rewrite a transcript synchronously.
    pub fn enhance(
        &self,
        transcription: &str,
        system_prompt: Option<&str>,
    ) -> Result<String, EnhancementError> {
        EnhancementModel::enhance(self, transcription, system_prompt)
    }
}

impl EnhancementModel for LlamaCppModel {
    fn name(&self) -> &str {
        "LlamaCpp"
    }

    fn submit(
        &self,
        transcription: &str,
        system_prompt: Option<&str>,
    ) -> Result<RewriteReply, EnhancementError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        let request = WorkerRequest {
            transcription: transcription.to_string(),
            system_prompt: system_prompt
                .unwrap_or(crate::config::DEFAULT_ENHANCEMENT_SYSTEM_PROMPT)
                .to_string(),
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
        Ok(reply_rx)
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

    let threads = if options.threads > 0 {
        options.threads
    } else {
        std::thread::available_parallelism()
            .map_or(4, |n| n.get())
            .min(8)
    };
    let n_threads = i32::try_from(threads).unwrap_or(4).max(1);
    let context_size = options.context_size.max(64);
    let make_ctx_params = |use_gpu: bool| {
        LlamaContextParams::default()
            .with_n_ctx(NonZeroU32::new(context_size))
            .with_n_batch(context_size)
            .with_n_threads(n_threads)
            .with_n_threads_batch(n_threads)
            .with_offload_kqv(use_gpu)
            .with_op_offload(use_gpu)
    };

    // LlamaModelParams::default() sets n_gpu_layers to -1 (all GPU layers).
    // Fall back to CPU if either GPU weight load or KV/compute context init fails.
    let want_gpu = options.gpu_enabled && backend.supports_gpu_offload();
    if want_gpu {
        let gpu_params = LlamaModelParams::default();
        match LlamaModel::load_from_file(&backend, &path, &gpu_params) {
            Ok(model) => match model.new_context(&backend, make_ctx_params(true)) {
                Ok(ctx) => {
                    serve_worker(
                        &path,
                        &model,
                        ctx,
                        true,
                        n_threads,
                        context_size,
                        &options,
                        init_tx,
                        req_rx,
                    );
                    return;
                }
                Err(ctx_err) => {
                    eprintln!(
                        "GPU context init failed for GGUF model ({:?}); falling back to CPU",
                        ctx_err
                    );
                }
            },
            Err(gpu_err) => {
                eprintln!(
                    "GPU load failed for GGUF model ({:?}); falling back to CPU",
                    gpu_err
                );
            }
        }
    }

    let cpu_params = LlamaModelParams::default().with_n_gpu_layers(0);
    let model = match LlamaModel::load_from_file(&backend, &path, &cpu_params) {
        Ok(model) => model,
        Err(e) => {
            let _ = init_tx.send(Err(EnhancementError::InferenceError(format!(
                "Failed to load GGUF model: {:?}",
                e
            ))));
            return;
        }
    };
    let ctx = match model.new_context(&backend, make_ctx_params(false)) {
        Ok(ctx) => ctx,
        Err(e) => {
            let _ = init_tx.send(Err(EnhancementError::InferenceError(format!(
                "Failed to create context: {:?}",
                e
            ))));
            return;
        }
    };

    serve_worker(
        &path,
        &model,
        ctx,
        false,
        n_threads,
        context_size,
        &options,
        init_tx,
        req_rx,
    );
}

#[allow(clippy::too_many_arguments)]
fn serve_worker(
    path: &Path,
    model: &LlamaModel,
    mut ctx: LlamaContext<'_>,
    using_gpu: bool,
    n_threads: i32,
    context_size: u32,
    options: &LlamaOptions,
    init_tx: mpsc::SyncSender<Result<(), EnhancementError>>,
    req_rx: mpsc::Receiver<WorkerRequest>,
) {
    let mode = if using_gpu { "GPU mode" } else { "CPU mode" };
    println!(
        "Loaded GGUF model from {} ({}, {} threads)",
        path.display(),
        mode,
        n_threads
    );

    let mut batch = LlamaBatch::new(context_size as usize, 1);
    let mut prefix_cache: Option<PrefixCache> = None;
    let mut piece_buf: Vec<u8> = Vec::with_capacity(64);
    let mut output_bytes: Vec<u8> = Vec::with_capacity(512);

    if let Some(sys_prompt) = options.warmup_system_prompt.as_deref() {
        warmup_prefix(
            model,
            &mut ctx,
            &mut batch,
            context_size,
            sys_prompt,
            &mut prefix_cache,
        );
    }

    if init_tx.send(Ok(())).is_err() {
        return;
    }

    while let Ok(req) = req_rx.recv() {
        let cancelled = || req.reply.is_closed();
        let result = (|| {
            let (prefix, suffix) = prompt_parts(model, &req.system_prompt)?;
            let vocab = model.vocab();
            let mut prefix_tokens = vocab.tokenize(prefix.as_bytes(), false, true);
            if vocab.should_add_bos() && prefix_tokens.first() != Some(&vocab.bos()) {
                prefix_tokens.insert(0, vocab.bos());
            }
            let ending = model.vocab().tokenize(suffix.as_bytes(), false, true);
            let available =
                (context_size as usize).saturating_sub(prefix_tokens.len() + ending.len());
            if available < 4 || options.max_tokens < 2 {
                return Err(EnhancementError::InferenceError(
                    "No room for a rewrite".into(),
                ));
            }
            // Reserve enough room to copy the input and emit an end token.
            let budget = (available / 2).min(options.max_tokens).saturating_sub(1);
            let mut output = String::new();
            for line in req.transcription.split_inclusive('\n') {
                let mut rest = line;
                while !rest.is_empty() {
                    if cancelled() {
                        return Err(EnhancementError::InferenceError("Rewrite cancelled".into()));
                    }
                    let trimmed = rest.trim_start();
                    output.push_str(&rest[..rest.len() - trimmed.len()]);
                    if trimmed.is_empty() {
                        break;
                    }
                    let part = fitting_part(model, trimmed.trim_end(), budget)?;
                    let mut tokens = model.vocab().tokenize(part.as_bytes(), false, false);
                    tokens.extend_from_slice(&ending);
                    let rewritten = run_inference(
                        model,
                        &mut ctx,
                        &mut batch,
                        context_size,
                        options.max_tokens,
                        &tokens,
                        &prefix,
                        &prefix_tokens,
                        &mut prefix_cache,
                        &mut piece_buf,
                        &mut output_bytes,
                        &cancelled,
                    )?;
                    if rewritten.is_empty() || rewritten.contains(['\n', '\r']) {
                        return Err(EnhancementError::InferenceError(
                            "Unexpected line structure".into(),
                        ));
                    }
                    output.push_str(&rewritten);
                    rest = &trimmed[part.len()..];
                }
            }
            Ok(output)
        })();
        let _ = req.reply.send(result);
    }
}

// Render only the framing as special tokens. Dictated template markers stay literal.
fn prompt_parts(model: &LlamaModel, system: &str) -> Result<(String, String), EnhancementError> {
    const SLOT: &str = "SONORI_TRANSCRIPT_7D61";
    let template = match model.chat_template(None) {
        Ok(t) => t,
        Err(llama_cpp_2::ChatTemplateError::MissingTemplate) => {
            LlamaChatTemplate::new("chatml").expect("literal has no NUL")
        }
        Err(e) => return Err(EnhancementError::TokenizerError(e.to_string())),
    };
    let source = template.to_str().unwrap_or_default();
    let message = |role: &str, content: &str| {
        LlamaChatMessage::new(role.into(), content.into())
            .map_err(|e| EnhancementError::TokenizerError(e.to_string()))
    };
    let chat = [message("system", system)?, message("user", SLOT)?];
    let mut rendered = match model.apply_chat_template(&template, &chat, true) {
        Ok(prompt) => prompt,
        Err(_) if source.contains("<|turn>") && source.contains("<turn|>") => {
            // Gemma 4 canonical <|turn> template (not recognized by llama_chat_apply_template).
            let no_think = source.contains("<|channel>thought\n<channel|>")
                || source.contains("<|channel>thought\\n<channel|>");
            let tail = if no_think {
                "<turn|>\n<|turn>model\n<|channel>thought\n<channel|>"
            } else {
                "<turn|>\n<|turn>model\n"
            };
            format!("<|turn>system\n{system}<turn|>\n<|turn>user\n{SLOT}{tail}")
        }
        Err(_) => {
            // llama.cpp does not recognize the BOS + role + newline format.
            if !["System", "User", "Assistant"]
                .iter()
                .all(|role| source.contains(&format!("bos_token + '{role}' + '\n'")))
                || !source.contains("eos_token + '\n'")
            {
                return Err(EnhancementError::TokenizerError(
                    "llama.cpp cannot render this model's chat template".into(),
                ));
            }
            let vocab = model.vocab();
            let marker = |token| {
                vocab
                    .text(token)
                    .and_then(|s| s.to_str().ok())
                    .ok_or_else(|| EnhancementError::TokenizerError("Missing chat marker".into()))
            };
            let bos = marker(vocab.bos())?;
            let eos = marker(vocab.eos())?;
            format!("{bos}System\n{system}{eos}\n{bos}User\n{SLOT}{eos}\n{bos}Assistant\n")
        }
    };
    // Prepend BOS when the Jinja template emits bos_token but llama.cpp's fallback omitted it.
    if source.contains("bos_token") {
        let vocab = model.vocab();
        if let Some(bos) = vocab.text(vocab.bos()).and_then(|s| s.to_str().ok()) {
            if !rendered.starts_with(bos) {
                rendered.insert_str(0, bos);
            }
        }
    }
    // Close thinking on models whose template disables reasoning with <think></think>.
    if source.contains("enable_thinking") && source.contains("<think></think>") {
        if let Some(stripped) = rendered
            .strip_suffix("<think>\n")
            .or_else(|| rendered.strip_suffix("<think>"))
        {
            rendered = format!("{stripped}<think></think>");
        } else if !rendered.ends_with("<think></think>") {
            rendered.push_str("<think></think>");
        }
    }
    let (prefix, suffix) = rendered
        .split_once(SLOT)
        .filter(|(_, end)| !end.contains(SLOT))
        .ok_or_else(|| {
            EnhancementError::TokenizerError("Template did not preserve the transcript slot".into())
        })?;
    Ok((prefix.into(), suffix.into()))
}

fn fitting_part<'a>(
    model: &LlamaModel,
    text: &'a str,
    budget: usize,
) -> Result<&'a str, EnhancementError> {
    let fits = |s: &str| model.vocab().tokenize(s.as_bytes(), false, false).len() <= budget;
    if fits(text) {
        return Ok(text);
    }
    let mut end = text.len();
    let mut start = 0;
    while end - start > 1 {
        let mid = text.floor_char_boundary((start + end) / 2);
        if mid == start {
            break;
        }
        if fits(&text[..mid]) {
            start = mid;
        } else {
            end = mid;
        }
    }
    let prefix = &text[..start];
    let cut = prefix
        .char_indices()
        .rev()
        .find_map(|(i, c)| {
            (i >= start / 2
                && matches!(c, '.' | '!' | '?' | '。' | '！' | '？')
                && text[i + c.len_utf8()..].starts_with(char::is_whitespace))
            .then_some(i + c.len_utf8())
        })
        .or_else(|| prefix.rfind(char::is_whitespace))
        .unwrap_or(start);
    let part = text[..cut].trim_end();
    if part.is_empty() || !fits(part) {
        return Err(EnhancementError::InferenceError(
            "Cannot fit text into context".into(),
        ));
    }
    Ok(part)
}

struct PrefixCache {
    prompt: String,
    len: usize,
    state: Option<SeqState>,
}

/// Prefills the static system prompt and runs one dummy decode step during background load
/// so GPU pipelines compile and the prefix cache is hot before the first dictation.
fn warmup_prefix(
    model: &LlamaModel,
    ctx: &mut llama_cpp_2::context::LlamaContext<'_>,
    batch: &mut LlamaBatch<'_>,
    context_size: u32,
    sys_prompt: &str,
    prefix_cache: &mut Option<PrefixCache>,
) {
    let start = Instant::now();
    let Ok((prefix, _)) = prompt_parts(model, sys_prompt) else {
        return;
    };
    let vocab = model.vocab();
    let mut prefix_tokens = vocab.tokenize(prefix.as_bytes(), false, true);
    if vocab.should_add_bos() && prefix_tokens.first() != Some(&vocab.bos()) {
        prefix_tokens.insert(0, vocab.bos());
    }
    if prefix_tokens.is_empty() || prefix_tokens.len() + 1 >= context_size as usize {
        return;
    }

    ctx.clear_kv_cache();
    batch.clear();
    for (i, token) in prefix_tokens.iter().enumerate() {
        if batch.add(*token, i as i32, &[0], false).is_err() {
            return;
        }
    }
    if ctx.decode(batch).is_err() {
        ctx.clear_kv_cache();
        return;
    }

    let state = ctx.state_seq_get(0, LlamaStateSeqFlags::empty()).ok();
    *prefix_cache = Some(PrefixCache {
        prompt: prefix,
        len: prefix_tokens.len(),
        state,
    });

    // Run a 1-token decode step to compile the single-token GPU decode pipeline too.
    batch.clear();
    if batch
        .add(vocab.bos(), prefix_tokens.len() as i32, &[0], true)
        .is_ok()
    {
        let _ = ctx.decode(batch);
    }

    println!(
        "[LlamaCpp] Warmup ({} prefix tokens): {:?}",
        prefix_tokens.len(),
        start.elapsed()
    );
}

fn run_inference(
    model: &LlamaModel,
    ctx: &mut llama_cpp_2::context::LlamaContext<'_>,
    batch: &mut LlamaBatch<'_>,
    context_size: u32,
    max_tokens: usize,
    suffix_tokens: &[llama_cpp_2::token::LlamaToken],
    sys_prompt: &str,
    prefix_tokens: &[llama_cpp_2::token::LlamaToken],
    prefix_cache: &mut Option<PrefixCache>,
    piece_buf: &mut Vec<u8>,
    output_bytes: &mut Vec<u8>,
    cancelled: &dyn Fn() -> bool,
) -> Result<String, EnhancementError> {
    let start = Instant::now();
    let vocab = model.vocab();

    // Reuse the cached system-prompt state via KV eviction, or sequence snapshot for hybrid models.
    let reused_prefix = if let Some(cached) = prefix_cache.as_ref() {
        if cached.prompt == sys_prompt && cached.len == prefix_tokens.len() && cached.len > 0 {
            if matches!(
                ctx.clear_kv_cache_seq(Some(0), Some(cached.len as u32), None),
                Ok(true)
            ) {
                true
            } else if let Some(state) = cached.state.as_ref() {
                ctx.clear_kv_cache();
                ctx.state_seq_set(state, 0).is_ok()
            } else {
                false
            }
        } else {
            false
        }
    } else {
        false
    };

    let prompt_len = prefix_tokens.len() + suffix_tokens.len();
    let prefill_count = if reused_prefix {
        suffix_tokens.len()
    } else {
        ctx.clear_kv_cache();
        *prefix_cache = None;
        if !prefix_tokens.is_empty() {
            batch.clear();
            for (i, token) in prefix_tokens.iter().enumerate() {
                batch.add(*token, i as i32, &[0], false).map_err(|e| {
                    EnhancementError::InferenceError(format!("Failed to add token: {e:?}"))
                })?;
            }
            if let Err(e) = ctx.decode(batch) {
                ctx.clear_kv_cache();
                return Err(EnhancementError::InferenceError(format!(
                    "Failed to decode prompt prefix: {e:?}"
                )));
            }
            let state = ctx.state_seq_get(0, LlamaStateSeqFlags::empty()).ok();
            *prefix_cache = Some(PrefixCache {
                prompt: sys_prompt.to_string(),
                len: prefix_tokens.len(),
                state,
            });
        }
        prompt_len
    };

    batch.clear();
    let last_suffix = suffix_tokens.len().saturating_sub(1);
    for (i, token) in suffix_tokens.iter().enumerate() {
        batch
            .add(
                *token,
                (prefix_tokens.len() + i) as i32,
                &[0],
                i == last_suffix,
            )
            .map_err(|e| EnhancementError::InferenceError(format!("Failed to add token: {e:?}")))?;
    }
    if let Err(e) = ctx.decode(batch) {
        ctx.clear_kv_cache();
        *prefix_cache = None;
        return Err(EnhancementError::InferenceError(format!(
            "Failed to decode prompt: {e:?}"
        )));
    }

    println!(
        "[LlamaCpp] Prefill ({} tokens{}): {:?}",
        prefill_count,
        if reused_prefix { ", prefix cached" } else { "" },
        start.elapsed()
    );

    // Match LFM3's recommended low-temperature sampling (temp 0.1, top_k 50, repeat penalty 1.1).
    let mut sampler = LlamaSampler::chain_simple([
        LlamaSampler::penalties(vocab.n_tokens(), 64, 1.1, 0.0, 0.0),
        LlamaSampler::top_k(50),
        LlamaSampler::temp(0.1),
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
        if cancelled() {
            return Err(EnhancementError::InferenceError("Rewrite cancelled".into()));
        }
        // llama_sampler_sample already accepts the selected token.
        let token = sampler.sample(ctx, batch.n_tokens() - 1);

        if vocab.is_eog(token) {
            ended = true;
            break;
        }

        if vocab.is_control(token) {
            return Err(EnhancementError::InferenceError(
                "Unexpected control token".into(),
            ));
        }
        piece_buf.clear();
        vocab.token_to_piece_into(token, piece_buf, false, None);

        output_bytes.extend_from_slice(piece_buf);
        token_count += 1;

        batch.clear();
        batch.add(token, n_cur, &[0], true).map_err(|e| {
            EnhancementError::InferenceError(format!("Failed to add token: {:?}", e))
        })?;

        if let Err(e) = ctx.decode(batch) {
            ctx.clear_kv_cache();
            *prefix_cache = None;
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

    let result = std::str::from_utf8(output_bytes)
        .map_err(|e| EnhancementError::TokenizerError(e.to_string()))?;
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
