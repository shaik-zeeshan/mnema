//! The **Hybrid Search** query-embedding seam (issue #124): embeds the search
//! query string into a **Semantic Search Vector** so the app-infra search path
//! can fuse a `vec0` KNN with the FTS5 **Text Search** ranking by RRF.
//!
//! app-infra takes no embedding-runtime dependency (the same boundary that keeps
//! `ai-runtime` out of it for User Context), so the *query* is embedded here, in
//! the desktop layer, and passed into `search_capture` as a pre-computed
//! `query_embedding`. When no **Semantic Search Model** is installed — the
//! default/Anthropic-only case — this returns `None` and search stays
//! keyword-only with no regression, exactly the **default-on but model-gated**
//! shape of local transcription/OCR. Mnema never auto-downloads a model.
//!
//! Search uses the ONE process-wide model instance the background indexers use
//! (`load_embedder`) — never a second copy of the weights. They yield to it: every
//! embed here stamps `note_search_embed`, and the background paths hold off while a
//! search is active. [`SemanticQueryEmbedderState`] keeps that instance warm across
//! keystrokes and lets go [`QUERY_EMBEDDER_IDLE_RELEASE`] after the last search; a
//! Settings model switch reloads it because the cache remembers which
//! provider/model it holds. The embed runs on a blocking thread because the candle
//! forward is synchronous model work (Metal GPU on macOS / candle-CPU elsewhere)
//! that must stay off the tokio reactor (ADR 0037).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use semantic_search::EmbedKind;
use tauri::Manager;

use crate::semantic_search_worker::{
    effective_semantic_search_settings, load_embedder, note_search_embed, remaining_of,
    resolve_selected_descriptor, search_embed_idle_for, selected_model_available, LoadedEmbedder,
};

/// How long after the last search the query cache lets go of the model. Its `Arc`
/// is the shared instance, so holding it costs nothing while a background indexer
/// is also using it — this only bounds how long search alone keeps it resident.
const QUERY_EMBEDDER_IDLE_RELEASE: Duration = Duration::from_secs(300);

/// The cached query embedder, shared as Tauri managed state across `search_capture`
/// calls. `None` until the first search runs with an installed model. A model
/// switch from Settings reloads it (the cache remembers its provider/model id).
///
/// `load_lock` serializes the take→load→embed→restore region so two searches
/// racing a *cold* load (or a model-switch reload) do not each pay the heavy
/// `load_embedder` cost: the second waiter awaits the in-flight load behind the
/// async lock and then reuses the cached embedder. It is a `tokio::sync::Mutex`
/// (not `std::Mutex`) precisely because it is held across the `.await` of the
/// blocking embed task; the `std::Mutex` around `cached` is only ever taken in
/// short, await-free critical sections (the invariant: no `std::Mutex` across an
/// await point).
#[derive(Default)]
pub struct SemanticQueryEmbedderState {
    cached: Mutex<Option<std::sync::Arc<LoadedEmbedder>>>,
    load_lock: tokio::sync::Mutex<()>,
    /// Whether the idle-release task is running (at most one per warm stretch).
    idle_release_armed: AtomicBool,
}

impl SemanticQueryEmbedderState {
    pub fn new() -> Self {
        Self::default()
    }
}

/// Whether the cached query embedder can still be handed to this search: the same
/// provider/model AND still inside the shared warm cap
/// ([`MAX_EMBEDDER_WARM_LIFETIME`](crate::semantic_search_worker::MAX_EMBEDDER_WARM_LIFETIME)).
///
/// The staleness half is not an optimization: a stale `Arc` kept here pins the
/// instance — and, on macOS, candle's never-swept Metal buffer pool — so both
/// workers' recycle would free nothing and their reload would leave a second full
/// model resident until this cache's idle release.
/// `warm_for` is a `Duration` (`loaded_at.elapsed()`), not the `Instant`, so the
/// boundary is testable without winding a real clock back — `Instant::checked_sub`
/// returns `None` on a host whose uptime is under the cap.
fn cached_embedder_is_reusable(
    provider: &str,
    model_id: &str,
    warm_for: std::time::Duration,
    descriptor: &semantic_search::SemanticSearchModelDescriptor,
) -> bool {
    provider == descriptor.provider
        && model_id == descriptor.model_id
        && warm_for < crate::semantic_search_worker::MAX_EMBEDDER_WARM_LIFETIME
}

/// Embed the search `query` into a **Semantic Search Vector** for **Hybrid
/// Search**, or `None` when **Semantic Search** is inert: no model installed,
/// the selection is disabled/unknown, an empty query, or a model load/embed
/// failure. A `None` never surfaces an error to the caller — search simply runs
/// keyword-only, the same "no usable runtime → feature unavailable" shape as
/// local transcription.
///
/// `query` is the operator-stripped residual body (see
/// `::app_infra::semantic_search_residual_query`), not the raw query — so
/// `app:`/`before:`/`source:` operators and quoted phrases never pollute the
/// meaning vector, and it matches what FTS ranks on. An all-operators query has an
/// empty residual, which the trim/empty-guard below resolves to `None`
/// (keyword-only).
///
/// The model load and the embed both run on a blocking thread because the candle
/// forward is synchronous model work (Metal GPU on macOS / candle-CPU elsewhere)
/// that must stay off the tokio reactor (and off the capture hot path — this is
/// user-initiated search, not capture).
pub async fn embed_search_query(
    app_handle: &tauri::AppHandle,
    state: &tauri::State<'_, SemanticQueryEmbedderState>,
    query: &str,
) -> Option<Vec<f32>> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return None;
    }

    let settings = effective_semantic_search_settings(app_handle);
    let app_data_dir = match app_handle.path().app_data_dir() {
        Ok(dir) => dir,
        Err(error) => {
            crate::native_capture::debug_log::log_warn(format!(
                "semantic query embed could not resolve app data dir: {error}"
            ));
            return None;
        }
    };

    // Model-gating: silent no-op when no model is installed (no error, no
    // auto-download). Routes through the resolver so a Custom-picked model is
    // recognized once installed; a corrupt marker is treated as unavailable.
    if !selected_model_available(&app_data_dir, &settings) {
        return None;
    }

    let descriptor = resolve_selected_descriptor(&settings)?;

    // Stamped before the load lock so the background indexers stop starting new
    // batches as early as possible; stamped again once the embed returns.
    note_search_embed();

    // Serialize the load→embed→restore region with the async load lock so two
    // searches racing a cold load (or model-switch reload) do not each pay the
    // heavy `load_embedder` cost: a concurrent search awaits the in-flight load
    // here and reuses the embedder the winner caches. Held across the blocking
    // embed `.await` below, so it must be the async lock — never a `std::Mutex`
    // across an await point. The `std::Mutex` around `cached` is still taken only
    // in short, await-free sections (take below, restore after the await).
    let _load_guard = state.load_lock.lock().await;

    // Take the cached embedder out of the std mutex for the blocking task (so we
    // never hold a std Mutex across an await), reloading if the selection changed,
    // then put it back. The async load lock above keeps the brief None window
    // between take and restore from racing a concurrent cold load.
    let cached = {
        let mut guard = state.cached.lock().unwrap_or_else(|poison| poison.into_inner());
        match guard.take() {
            Some(loaded)
                if cached_embedder_is_reusable(
                    &loaded.provider,
                    &loaded.model_id,
                    loaded.loaded_at.elapsed(),
                    &descriptor,
                ) =>
            {
                Some(loaded)
            }
            // A different model (Settings switch), an instance warm past the shared
            // cap, or nothing cached: drop the `Arc` here (so the shared instance can
            // actually be freed) and reload below.
            _ => None,
        }
    };

    let query = trimmed.to_string();
    let result = tauri::async_runtime::spawn_blocking(move || {
        let loaded = match cached {
            Some(loaded) => loaded,
            // The shared instance: free when a background indexer already has it
            // warm, and never a second copy of the weights.
            None => match load_embedder(&app_data_dir, &descriptor) {
                Ok(loaded) => loaded,
                Err(error) => {
                    crate::native_capture::debug_log::log_warn(format!(
                        "semantic query embed failed to load model '{}/{}': {error}",
                        descriptor.provider, descriptor.model_id
                    ));
                    return None;
                }
            },
        };
        // The query embed runs at the blocking thread's DEFAULT QoS. The retired
        // backfill per-thread background-QoS downclock is gone under candle (ADR
        // 0037), so there is no QoS to deliberately leave un-backgrounded here; this
        // is simply user-initiated, latency-sensitive search work. `embed_text` is
        // `&self`-immutable, so the embedder needs no `mut`.
        let vector = loaded
            .embedder
            .embed_text(&query, EmbedKind::Query)
            .map_err(|error| error.to_string());
        Some((loaded, vector))
    })
    .await;

    let (loaded, vector) = match result {
        Ok(Some((loaded, vector))) => (loaded, vector),
        Ok(None) => return None,
        Err(error) => {
            crate::native_capture::debug_log::log_warn(format!(
                "semantic query embed task panicked/cancelled: {error}"
            ));
            return None;
        }
    };

    note_search_embed();

    // Restore the embedder for the next search — unless it is already warm past the
    // shared cap, in which case drop the `Arc` here instead of parking it. A parked
    // one is let go by the idle-release task once searching stops.
    if !loaded.is_stale() {
        let mut guard = state.cached.lock().unwrap_or_else(|poison| poison.into_inner());
        *guard = Some(loaded);
        drop(guard);
        arm_idle_release(app_handle, state);
    }

    match vector {
        // Mirror the write-path guard (`store_vector` rejects non-finite
        // components): a NaN/inf component would yield non-deterministic KNN
        // ordering, so drop the vector and fall back to the keyword-only path the
        // function already takes when there is no usable semantic vector.
        Ok(vector) if vector.iter().any(|component| !component.is_finite()) => {
            crate::native_capture::debug_log::log_warn(
                "semantic query embed produced a non-finite component; \
                 falling back to keyword-only search"
                    .to_string(),
            );
            None
        }
        Ok(vector) => Some(vector),
        Err(error) => {
            crate::native_capture::debug_log::log_warn(format!(
                "semantic query embed failed: {error}"
            ));
            None
        }
    }
}

/// Start the task that drops the cached embedder [`QUERY_EMBEDDER_IDLE_RELEASE`]
/// after the last search, unless one is already running. Without it a single
/// search would keep the model resident until the next one, which may never come.
fn arm_idle_release(app_handle: &tauri::AppHandle, state: &SemanticQueryEmbedderState) {
    if state.idle_release_armed.swap(true, Ordering::AcqRel) {
        return;
    }
    let app_handle = app_handle.clone();
    tauri::async_runtime::spawn(async move {
        let state = app_handle.state::<SemanticQueryEmbedderState>();
        let release_due_in = || {
            search_embed_idle_for().and_then(|idle| remaining_of(QUERY_EMBEDDER_IDLE_RELEASE, idle))
        };
        loop {
            if let Some(wait) = release_due_in() {
                tokio::time::sleep(wait).await;
                continue;
            }
            // Re-check under the load lock: a search holds it from take to restore
            // (and across its own `arm_idle_release`), so clearing + disarming here
            // can never interleave with one.
            let _load_guard = state.load_lock.lock().await;
            if release_due_in().is_some() {
                continue;
            }
            let released = state
                .cached
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .take();
            state.idle_release_armed.store(false, Ordering::Release);
            // Freed outside the std mutex; if a background indexer still holds the
            // instance this only drops a reference.
            drop(released);
            break;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::semantic_search_worker::MAX_EMBEDDER_WARM_LIFETIME;
    use capture_types::default_semantic_search_settings;

    fn nomic_descriptor() -> semantic_search::SemanticSearchModelDescriptor {
        resolve_selected_descriptor(&default_semantic_search_settings())
            .expect("the default English tier resolves")
    }

    #[test]
    fn the_query_cache_releases_an_embedder_warm_past_the_shared_cap() {
        let descriptor = nomic_descriptor();

        // A freshly loaded instance is reused across keystrokes (the whole point of
        // the cache).
        assert!(cached_embedder_is_reusable(
            &descriptor.provider,
            &descriptor.model_id,
            Duration::ZERO,
            &descriptor
        ));

        // A Settings model switch is still a miss.
        assert!(!cached_embedder_is_reusable(
            "some-other-provider",
            &descriptor.model_id,
            Duration::ZERO,
            &descriptor
        ));

        // ...and so is an instance warm past the shared cap: keeping its `Arc` past
        // the cap pins the process-wide embedder (and candle's never-swept Metal
        // buffer pool), so both workers' recycle frees nothing and their reload
        // leaves a SECOND full model resident.
        assert!(
            !cached_embedder_is_reusable(
                &descriptor.provider,
                &descriptor.model_id,
                MAX_EMBEDDER_WARM_LIFETIME,
                &descriptor
            ),
            "a query embedder warm past MAX_EMBEDDER_WARM_LIFETIME must be dropped, \
             not pinned forever"
        );
    }

    /// The one rule behind both timers: the background indexers' search-priority
    /// hold-off and this cache's idle release.
    #[test]
    fn a_window_has_time_left_only_until_it_has_fully_elapsed() {
        let window = Duration::from_secs(2);
        assert_eq!(remaining_of(window, Duration::ZERO), Some(window));
        assert_eq!(
            remaining_of(window, Duration::from_millis(1500)),
            Some(Duration::from_millis(500))
        );
        assert_eq!(remaining_of(window, window), None);
        assert_eq!(remaining_of(window, Duration::from_secs(60)), None);
    }

    /// `gte-modernbert-base` shares nomic's 768-dim width, so a dimension check
    /// could never substitute for the `model_id` clause: reusing the cached nomic
    /// embedder for a gte selection would embed the query with the wrong model and
    /// still produce a "valid-looking" 768-wide vector. Only the id distinguishes
    /// them.
    #[test]
    fn a_same_width_model_switch_is_still_a_cache_miss() {
        let descriptor = nomic_descriptor();
        assert!(!cached_embedder_is_reusable(
            &descriptor.provider,
            "gte-modernbert-base",
            Duration::ZERO,
            &descriptor
        ));
    }
}
