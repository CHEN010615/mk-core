use std::{
    ffi::{c_char, c_void, CString},
    ops::Range,
    path::Path,
    ptr::{self, NonNull},
    slice,
    sync::Once,
};

use mk_ports::{
    CancelToken, EmbeddingFailure, EmbeddingProfile, Pooling, PortError, Result, Vector,
};
use unicode_normalization::UnicodeNormalization;

use crate::EmbedOptions;

// Bindgen preserves the names and complete struct layouts of the pinned C ABI.
#[expect(non_camel_case_types, dead_code, reason = "generated foreign ABI")]
mod ffi {
    include!(concat!(env!("OUT_DIR"), "/llama.rs"));
}

const LOAD: PortError = PortError::EmbeddingFailed(EmbeddingFailure::Load);
const INFERENCE: PortError = PortError::EmbeddingFailed(EmbeddingFailure::Inference);

struct Model(NonNull<ffi::llama_model>);
struct Context(NonNull<ffi::llama_context>);
struct Batch(NonNull<ffi::llama_batch_ext>);

impl Drop for Model {
    fn drop(&mut self) {
        unsafe { ffi::llama_model_free(self.0.as_ptr()) }
    }
}

impl Drop for Context {
    fn drop(&mut self) {
        unsafe { ffi::llama_free(self.0.as_ptr()) }
    }
}

impl Drop for Batch {
    fn drop(&mut self) {
        unsafe { ffi::llama_batch_ext_free(self.0.as_ptr()) }
    }
}

pub(crate) struct Session {
    // Drop the batch before its context, then the context before its model.
    batch: Batch,
    context: Context,
    model: Model,
    pub(crate) batch_size: usize,
    pub(crate) token_limit: usize,
    pub(crate) submit_limit: usize,
    interruptible: bool,
}

// A session owns its native pointers. The embedder serializes access with its Mutex.
unsafe impl Send for Session {}

unsafe extern "C" fn discard_log(_: ffi::ggml_log_level, _: *const c_char, _: *mut c_void) {}

unsafe extern "C" fn abort_requested(data: *mut c_void) -> bool {
    unsafe { &*data.cast::<CancelToken>() }.is_cancelled()
}

pub(crate) fn check_cancelled(cancel: &CancelToken) -> Result<()> {
    if cancel.is_cancelled() {
        return Err(PortError::Cancelled);
    }
    Ok(())
}

impl Session {
    pub(crate) fn load(
        path: &Path,
        profile: &EmbeddingProfile,
        options: EmbedOptions,
    ) -> Result<Self> {
        let threads =
            i32::try_from(options.threads.get()).map_err(|_| PortError::InvalidArgument)?;
        static BACKEND: Once = Once::new();
        BACKEND.call_once(|| unsafe {
            // Native diagnostics can include model paths and raw inputs.
            ffi::llama_log_set(Some(discard_log), ptr::null_mut());
            ffi::llama_backend_init();
        });

        let path = CString::new(path.as_os_str().as_encoded_bytes()).map_err(|_| LOAD)?;
        let mut model_params = unsafe { ffi::llama_model_default_params() };
        model_params.n_gpu_layers = if cfg!(feature = "metal") { i32::MAX } else { 0 };
        let model = Model(
            NonNull::new(unsafe { ffi::llama_model_load_from_file(path.as_ptr(), model_params) })
                .ok_or(LOAD)?,
        );
        let dimensions = unsafe { ffi::llama_model_n_embd_out(model.0.as_ptr()) };
        if usize::try_from(dimensions).ok() != Some(profile.dimensions.get()) {
            return Err(PortError::Internal);
        }

        let batch_size = options
            .batch_size
            .get()
            .min(unsafe { ffi::llama_max_parallel_sequences() });
        // Metal's single-row and multi-row kernels can exceed the port's element tolerance.
        let batch_size = if cfg!(feature = "metal") {
            1
        } else {
            batch_size
        };
        let vocab = unsafe { ffi::llama_model_get_vocab(model.0.as_ptr()) };
        let mut overhead = 0;
        for prefix in [&profile.document_prefix, &profile.query_prefix] {
            overhead = overhead.max(token_count(vocab, prefix, true).ok_or(PortError::Internal)?);
        }
        let training_capacity =
            u32::try_from(unsafe { ffi::llama_model_n_ctx_train(model.0.as_ptr()) })
                .map_err(|_| PortError::Internal)?;
        let needed = profile
            .max_tokens
            .checked_add(overhead as u32)
            .ok_or(PortError::Internal)?;
        if needed == 0 || needed > training_capacity {
            return Err(PortError::Internal);
        }
        // b12925 reserves context in 256-token blocks. Use the reserved space as the batch budget.
        let window = needed.next_multiple_of(256).min(training_capacity);
        let mut context_params = unsafe { ffi::llama_context_default_params() };
        context_params.embeddings = true;
        context_params.kv_unified = true;
        context_params.n_threads = threads;
        context_params.n_threads_batch = threads;
        context_params.n_seq_max = batch_size as u32;
        context_params.n_ctx = window;
        match profile.pooling {
            Pooling::Mean => {
                context_params.pooling_type = ffi::LLAMA_POOLING_TYPE_MEAN;
                // The full span contributes to Mean, and Flash changes E5's batch results.
                context_params.n_batch = window;
                context_params.flash_attn_type = ffi::LLAMA_FLASH_ATTN_TYPE_DISABLED;
            }
            Pooling::LastToken => {
                context_params.pooling_type = ffi::LLAMA_POOLING_TYPE_LAST;
                // b12925 can allocate vocabulary logits for every row in the logical batch.
                context_params.n_batch = window.min(512);
            }
        }
        context_params.n_ubatch = context_params.n_batch;
        let context = Context(
            NonNull::new(unsafe { ffi::llama_init_from_model(model.0.as_ptr(), context_params) })
                .ok_or(LOAD)?,
        );
        let batch = Batch(
            NonNull::new(unsafe { ffi::llama_batch_ext_init(context.0.as_ptr()) }).ok_or(LOAD)?,
        );
        let token_limit = window.min(unsafe { ffi::llama_n_ctx_seq(context.0.as_ptr()) }) as usize;
        let submit_limit = unsafe { ffi::llama_n_batch(context.0.as_ptr()) } as usize;
        Ok(Self {
            batch,
            context,
            model,
            batch_size,
            token_limit,
            submit_limit,
            interruptible: cfg!(feature = "metal") && profile.pooling == Pooling::LastToken,
        })
    }

    fn vocab(&self) -> *const ffi::llama_vocab {
        unsafe { ffi::llama_model_get_vocab(self.model.0.as_ptr()) }
    }

    fn prepare_body(&self, text: &str) -> (String, usize) {
        // Trim Unicode whitespace from the NFC output. Changing this rule changes stored vectors
        // (see the 2026-12-07 embedding preprocessing version proposal).
        let mut body: String = text.nfc().skip_while(|c| c.is_whitespace()).collect();
        body.truncate(body.trim_end_matches(char::is_whitespace).len());
        // The infallible port treats inputs outside the C ABI's range as over budget.
        let count = token_count(self.vocab(), &body, false).unwrap_or(usize::MAX);
        (body, count)
    }

    pub(crate) fn count_tokens(&self, text: &str) -> usize {
        self.prepare_body(text).1
    }

    pub(crate) fn prepare(
        &self,
        text: &str,
        prefix: &str,
        max_tokens: u32,
    ) -> Result<Vec<ffi::llama_token>> {
        let (body, count) = self.prepare_body(text);
        if body.is_empty() || count > max_tokens as usize {
            return Err(PortError::InvalidArgument);
        }
        let mut formatted = String::new();
        formatted
            .try_reserve_exact(prefix.len() + body.len())
            .map_err(|_| PortError::OutOfMemory)?;
        formatted.push_str(prefix);
        formatted.push_str(&body);
        let vocab = self.vocab();
        let length = token_count(vocab, &formatted, true).ok_or(PortError::InvalidArgument)?;
        if length == 0 || length > self.token_limit {
            return Err(PortError::InvalidArgument);
        }
        let mut tokens = Vec::new();
        tokens
            .try_reserve_exact(length)
            .map_err(|_| PortError::OutOfMemory)?;
        let written = unsafe {
            ffi::llama_tokenize(
                vocab,
                formatted.as_ptr().cast(),
                formatted.len() as i32,
                tokens.as_mut_ptr(),
                length as i32,
                true,
                false,
            )
        };
        if written != length as i32 {
            return Err(INFERENCE);
        }
        // The native tokenizer initialized exactly length entries.
        unsafe { tokens.set_len(length) };
        Ok(tokens)
    }

    pub(crate) fn run(
        &mut self,
        inputs: &[Vec<ffi::llama_token>],
        dimensions: usize,
        output: &mut Vec<Vector>,
        cancel: &CancelToken,
    ) -> Result<()> {
        let batch = self.batch.0.as_ptr();
        unsafe {
            // Reset every sequence and position. Clearing the backing KV buffers too
            // would rewrite the entire context window even for a short query.
            ffi::llama_memory_clear(ffi::llama_get_memory(self.context.0.as_ptr()), false);
            ffi::llama_batch_ext_clear(batch);
        }
        let mut pending = 0;
        let mut next_output = 0;
        for (seq, tokens) in inputs.iter().enumerate() {
            for (position, &token) in tokens.iter().enumerate() {
                unsafe {
                    let row = ffi::llama_batch_ext_add_token(batch, seq as i32, token);
                    if row < 0
                        || !ffi::llama_batch_ext_set_pos(batch, row, &(position as i32))
                        || !ffi::llama_batch_ext_set_output_embd(batch, row, true)
                    {
                        return Err(INFERENCE);
                    }
                }
                pending += 1;
                if pending == self.submit_limit {
                    let complete = seq + usize::from(position + 1 == tokens.len());
                    self.submit(next_output..complete, dimensions, output, cancel)?;
                    next_output = complete;
                    pending = 0;
                }
            }
        }
        if pending != 0 {
            self.submit(next_output..inputs.len(), dimensions, output, cancel)?;
        }
        Ok(())
    }

    fn submit(
        &mut self,
        complete: Range<usize>,
        dimensions: usize,
        output: &mut Vec<Vector>,
        cancel: &CancelToken,
    ) -> Result<()> {
        check_cancelled(cancel)?;
        let ctx = self.context.0.as_ptr();
        let batch = self.batch.0.as_ptr();
        unsafe {
            // The session is exclusive. Keep the borrowed token installed only through sync.
            if self.interruptible {
                ffi::llama_set_abort_callback(
                    ctx,
                    Some(abort_requested),
                    ptr::from_ref(cancel).cast_mut().cast(),
                );
            }
            let result = ffi::llama_process(ctx, ffi::LLAMA_PROCESS_TYPE_DECODE, batch);
            // An unfinished sequence has no vector read to synchronize outstanding Metal work.
            ffi::llama_synchronize(ctx);
            if self.interruptible {
                ffi::llama_set_abort_callback(ctx, None, ptr::null_mut());
            }
            check_cancelled(cancel)?;
            // The C ABI merges allocation and other compute failures into the same return code.
            if result != 0 {
                return Err(INFERENCE);
            }
            // Copy completed last-token vectors before the next request replaces them.
            for seq in complete {
                let values = NonNull::new(ffi::llama_get_embeddings_seq(ctx, seq as i32))
                    .ok_or(INFERENCE)?;
                // Output dimensions were checked at load. Copy while this context is exclusively held.
                output.push(normalize(slice::from_raw_parts(
                    values.as_ptr(),
                    dimensions,
                ))?);
            }
            ffi::llama_batch_ext_clear(batch);
        }
        Ok(())
    }
}

fn token_count(vocab: *const ffi::llama_vocab, text: &str, special: bool) -> Option<usize> {
    let bytes = i32::try_from(text.len()).ok()?;
    let count = unsafe {
        ffi::llama_tokenize(
            vocab,
            text.as_ptr().cast(),
            bytes,
            ptr::null_mut(),
            0,
            special,
            false,
        )
    };
    // With zero output capacity b12925 returns the negated needed count or INT32_MIN on overflow.
    count.checked_neg().map(|count| count as usize)
}

fn normalize(values: &[f32]) -> Result<Vector> {
    let norm = values
        .iter()
        .map(|&value| f64::from(value).powi(2))
        .sum::<f64>()
        .sqrt();
    if !norm.is_finite() || norm == 0.0 {
        return Err(INFERENCE);
    }
    let mut normalized = Vec::new();
    normalized
        .try_reserve_exact(values.len())
        .map_err(|_| PortError::OutOfMemory)?;
    normalized.extend(values.iter().map(|&value| (f64::from(value) / norm) as f32));
    Ok(Vector(normalized))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::num::NonZeroUsize;

    #[test]
    fn prepared_token_ids_match_for_canonical_and_trimmed_bodies() {
        let options = EmbedOptions {
            threads: NonZeroUsize::new(2).unwrap(),
            batch_size: NonZeroUsize::new(1).unwrap(),
        };
        for stories in [true, false] {
            let (descriptor, path) = crate::test_support::model(stories);
            let profile = &descriptor.profile;
            let session = Session::load(path, profile, options).unwrap();
            for prefix in [&profile.document_prefix, &profile.query_prefix] {
                for (left, right) in [
                    ("e\u{301}", "é"),
                    ("a\u{301}\u{323}", "a\u{323}\u{301}"),
                    ("\u{a0} alpha \r\n\u{3000}", "alpha"),
                ] {
                    let left = session.prepare(left, prefix, profile.max_tokens).unwrap();
                    let right = session.prepare(right, prefix, profile.max_tokens).unwrap();
                    assert_eq!(left, right, "{} {prefix:?}", descriptor.name);
                }
            }
        }
    }

    #[test]
    fn empty_prepared_body_is_rejected_even_with_a_prefix() {
        let (descriptor, path) = crate::test_support::model(true);
        let options = EmbedOptions {
            threads: NonZeroUsize::new(2).unwrap(),
            batch_size: NonZeroUsize::new(1).unwrap(),
        };
        let profile = &descriptor.profile;
        let session = Session::load(path, profile, options).unwrap();
        for body in ["", " \t\n\u{a0}\u{3000}"] {
            assert_eq!(
                session.prepare(body, &profile.query_prefix, profile.max_tokens),
                Err(PortError::InvalidArgument)
            );
            assert_eq!(session.count_tokens(body), 0);
        }
    }

    #[cfg(feature = "metal")]
    #[test]
    fn metal_cancels_before_committing_a_short_graph() {
        // A graph that fits in one command buffer never reaches a between-buffer checkpoint.
        unsafe extern "C" fn stop_during_encoding(data: *mut c_void) -> bool {
            let checks = unsafe { &mut *data.cast::<usize>() };
            *checks += 1;
            *checks == 2
        }

        unsafe {
            let backend = ffi::ggml_backend_metal_init();
            assert!(!backend.is_null());
            let ctx = ffi::ggml_init(ffi::ggml_init_params {
                mem_size: 65536,
                mem_buffer: ptr::null_mut(),
                no_alloc: true,
            });
            assert!(!ctx.is_null());
            let graph = ffi::ggml_new_graph_custom(ctx, 8, false);
            let x = ffi::ggml_new_tensor_1d(ctx, ffi::GGML_TYPE_F32, 32);
            ffi::ggml_build_forward_expand(graph, ffi::ggml_sqr(ctx, ffi::ggml_sqr(ctx, x)));
            let buffer = ffi::ggml_backend_alloc_ctx_tensors(ctx, backend);
            assert!(!buffer.is_null());
            let mut checks = 0usize;
            ffi::ggml_backend_metal_set_abort_callback(
                backend,
                Some(stop_during_encoding),
                ptr::from_mut(&mut checks).cast(),
            );
            let status = ffi::ggml_backend_graph_compute(backend, graph);
            ffi::ggml_backend_metal_set_abort_callback(backend, None, ptr::null_mut());
            let retry = ffi::ggml_backend_graph_compute(backend, graph);
            ffi::ggml_backend_buffer_free(buffer);
            ffi::ggml_free(ctx);
            ffi::ggml_backend_free(backend);
            assert_eq!(status, ffi::GGML_STATUS_ABORTED);
            assert_eq!(retry, ffi::GGML_STATUS_SUCCESS);
        }
    }

    #[cfg(feature = "metal")]
    #[test]
    fn metal_aborts_a_running_graph_and_reuses_the_context() {
        unsafe extern "C" fn abort(_: *mut c_void) -> bool {
            true
        }

        let (descriptor, path) = crate::test_support::model(true);
        let options = EmbedOptions {
            threads: NonZeroUsize::new(2).unwrap(),
            batch_size: NonZeroUsize::new(1).unwrap(),
        };
        let mut session = Session::load(path, &descriptor.profile, options).unwrap();
        let tokens = session.prepare("alpha", "passage: ", 32).unwrap();
        let mut output = Vec::new();
        let cancel = CancelToken::new();
        let input = slice::from_ref(&tokens);
        session.run(input, 64, &mut output, &cancel).unwrap();
        let ctx = session.context.0.as_ptr();
        let batch = session.batch.0.as_ptr();
        unsafe {
            // CPU splits also call the abort hook. They cannot interrupt the Metal graph.
            let metal = ffi::ggml_backend_reg_by_name(c"MTL".as_ptr());
            assert!(!metal.is_null());
            assert!(!ffi::ggml_backend_reg_get_proc_address(
                metal,
                c"ggml_backend_set_abort_callback".as_ptr(),
            )
            .is_null());
            ffi::llama_memory_clear(ffi::llama_get_memory(ctx), true);
            let row = ffi::llama_batch_ext_add_token(batch, 0, tokens[0]);
            assert_eq!(row, 0);
            assert!(ffi::llama_batch_ext_set_pos(batch, row, &0));
            assert!(ffi::llama_batch_ext_set_output_embd(batch, row, true));
            ffi::llama_set_abort_callback(ctx, Some(abort), ptr::null_mut());
            let result = ffi::llama_process(ctx, ffi::LLAMA_PROCESS_TYPE_DECODE, batch);
            ffi::llama_synchronize(ctx);
            ffi::llama_set_abort_callback(ctx, None, ptr::null_mut());
            assert_eq!(
                result, 2,
                "llama.cpp must abort before producing embeddings"
            );
        }
        session.run(input, 64, &mut output, &cancel).unwrap();
        assert_eq!(output[0], output[1]);
    }

    #[cfg(not(feature = "metal"))]
    unsafe extern "C" fn cancel_while_computing(data: *mut c_void) -> bool {
        unsafe { (&*data.cast::<CancelToken>()).cancel() };
        false
    }

    #[cfg(not(feature = "metal"))]
    #[test]
    fn final_batch_reports_cancelled_when_native_cpu_finishes() {
        let (descriptor, path) = crate::test_support::model(true);
        let options = EmbedOptions {
            threads: NonZeroUsize::new(2).unwrap(),
            batch_size: NonZeroUsize::new(1).unwrap(),
        };
        let cancel = CancelToken::new();
        let mut session = Session::load(path, &descriptor.profile, options).unwrap();
        unsafe {
            ffi::llama_set_abort_callback(
                session.context.0.as_ptr(),
                Some(cancel_while_computing),
                ptr::from_ref(&cancel).cast_mut().cast(),
            );
        }
        let tokens = session.prepare("alpha", "passage: ", 32).unwrap();
        let mut output = Vec::new();
        let result = session.run(&[tokens], 64, &mut output, &cancel);
        assert!(
            cancel.is_cancelled(),
            "the real CPU graph called the callback"
        );
        assert_eq!(result, Err(PortError::Cancelled));
        assert!(output.is_empty());
    }
}
