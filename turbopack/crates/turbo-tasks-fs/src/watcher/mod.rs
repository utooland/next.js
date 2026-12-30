#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
mod batch_schedule;
mod fs_api;
#[cfg(test)]
mod mock_fs_api;

use std::{
    any::Any,
    borrow::Cow,
    cell::LazyCell,
    collections::BTreeSet,
    fmt,
    path::{Component, Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
use std::{
    env,
    sync::{
        LazyLock,
        mpsc::{Receiver, RecvTimeoutError, channel},
    },
};

#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
use anyhow::Context;
use anyhow::Result;
use bincode::{
    Decode, Encode,
    de::Decoder,
    enc::Encoder,
    error::{DecodeError, EncodeError},
};
use bitflags::bitflags;
use indexmap::map::{RawEntryApiV1, raw_entry_v1::RawEntryMut};
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
use notify::{Config, PollWatcher, RecommendedWatcher, Watcher};
use notify_types::event::{Event, EventKind, MetadataKind, ModifyKind, RenameMode};
use regex::RegexSet;
use tokio::sync::{RwLock, RwLockWriteGuard};
use tracing::instrument;
use turbo_rcstr::RcStr;
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
use turbo_tasks::spawn_thread;
use turbo_tasks::{
    FxIndexMap, FxIndexSet, InvalidationReason, InvalidationReasonKind, Invalidator, ResolvedVc,
    TraitRef, TurboTasksApi, util::StaticOrArc,
};

#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
use crate::invalidation::WatchStart;
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
use crate::watcher::batch_schedule::BatchSchedule;
use crate::{
    format_absolute_fs_path, invalidation::WatchChange, invalidator_map::InvalidatorMap,
    path_map::OrderedPathMapExt, watcher::fs_api::DiskFileSystemWatcherApi,
};

/// Overrides [`DiskWatcherConfig::recursive_mode`]. Users shouldn't need to set this, this is
/// intended only for debugging purposes. A warning is printed to stderr when it is set.
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
static FORCED_WATCH_RECURSIVE_MODE: LazyLock<Option<DiskWatcherRecursiveMode>> =
    LazyLock::new(|| {
        let Ok(raw) = env::var("TURBO_TASKS_FORCE_WATCH_MODE") else {
            return None;
        };
        let mode = match raw.as_str() {
            "recursive" => DiskWatcherRecursiveMode::Recursive,
            "nonrecursive" => DiskWatcherRecursiveMode::NonRecursive,
            _ => {
                eprintln!(
                    "unsupported `TURBO_TASKS_FORCE_WATCH_MODE`, must be `recursive` or \
                     `nonrecursive`"
                );
                return None;
            }
        };
        eprintln!(
            "WARNING: TURBO_TASKS_FORCE_WATCH_MODE={raw} is set, forcing the file watching mode. \
             This is a debugging option and is not expected to be set otherwise."
        );
        Some(mode)
    });

#[turbo_tasks::task_input]
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Encode, Decode)]
pub struct DiskWatcherConfig {
    /// Whether to let the [`notify::Watcher`] recurse into subdirectories itself, or to track and
    /// watch each directory we care about ourselves.
    ///
    /// [`None`] picks a default based on the platform and [`Self::poll_interval`], which is
    /// normally what you want.
    ///
    /// The `TURBO_TASKS_FORCE_WATCH_MODE` environment variable will override this configuration
    /// value (intended for debugging purposes).
    pub recursive_mode: Option<DiskWatcherRecursiveMode>,
    /// Poll the filesystem at this interval instead of using the platform's native file watching,
    /// for cases where native watching doesn't work (e.g. some Docker setups). This is slow and
    /// inefficient, it should only be used as a last resort.
    ///
    /// [`None`] disables polling, using the platform's native watcher ([`RecommendedWatcher`])
    /// instead of [`PollWatcher`].
    pub poll_interval: Option<Duration>,
    /// Attach an [`InvalidationReason`] to every invalidation the watcher causes (`WatchStart`,
    /// `WatchChange`, or `InvalidateRescan`), so that it can be reported to the user.
    ///
    /// This costs an extra allocation per invalidated path, so it's only worth enabling when
    /// something actually consumes the reasons.
    pub report_invalidation_reason: bool,
    /// Match watch ignores against paths within the watched root. By default, watch ignores
    /// match components of the absolute event path, including the root and its ancestors.
    pub ignore_paths_relative_to_root: bool,

    /// How long to keep a batch of filesystem events open, waiting for more events, before
    /// flushing invalidations. Batching coalesces bursts (e.g. a `git checkout`) into a single
    /// invalidation pass and avoids reading half-written files.
    ///
    /// If set too low (<10ms), this is known to cause partial file reads on Linux where `inotify`
    /// has very low latency.
    pub batch_delay: Duration,
    /// When [`DiskWatcherPathMatcher::match_path`] returns `true`, we will extend the batch by
    /// [`Self::extended_batch_delay_duration`].
    pub extended_batch_delay_matcher: Option<ResolvedVc<Box<dyn DiskWatcherPathMatcher>>>,
    /// The idle period required to close a batch once [`Self::extended_batch_delay_matcher`] has
    /// matched. Unused when there is no matcher.
    pub extended_batch_delay_duration: Duration,

    /// If a single batch stays open at least this long, emit a `FilesystemSettlingEvent`
    /// compilation event so the user knows why work has stalled. Repeated events within the same
    /// batch back off exponentially, up to [`Self::settling_event_max_delay`].
    pub settling_event_initial_delay: Duration,
    /// Upper bound for the exponentially increasing interval between repeated
    /// `FilesystemSettlingEvent`s within a single batch.
    pub settling_event_max_delay: Duration,
}

impl Default for DiskWatcherConfig {
    fn default() -> Self {
        Self {
            recursive_mode: None,
            poll_interval: None,
            report_invalidation_reason: false,
            ignore_paths_relative_to_root: false,
            batch_delay: Duration::from_millis(10),
            extended_batch_delay_matcher: None,
            extended_batch_delay_duration: Duration::from_millis(200),
            settling_event_initial_delay: Duration::from_millis(500),
            settling_event_max_delay: Duration::from_secs(60),
        }
    }
}

/// Matches absolute paths reported by the filesystem watcher. See
/// [`DiskWatcherConfig::extended_batch_delay_matcher`].
#[turbo_tasks::value_trait]
pub trait DiskWatcherPathMatcher {
    /// Called on the watcher thread once per path of every incoming event, so this should be
    /// cheap and must not block.
    fn match_path(&self, path: &Path) -> bool;
}

/// Equivalent to [`notify::RecursiveMode`], but implements traits needed by [`turbo_tasks`].
///
/// When using [`Self::Recursive`], [`notify::Watcher`] will recursively track all contents
/// of the filesystem root. This should only be used on platforms with efficient recursive watcher
/// implementations (i.e. macOS and Windows).
///
/// When using [`Self::NonRecursive`], we only track previously read files and their parent
/// directories.
#[turbo_tasks::task_input]
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Encode, Decode)]
pub enum DiskWatcherRecursiveMode {
    Recursive,
    NonRecursive,
}

#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
impl From<DiskWatcherRecursiveMode> for notify::RecursiveMode {
    fn from(value: DiskWatcherRecursiveMode) -> Self {
        match value {
            DiskWatcherRecursiveMode::Recursive => notify::RecursiveMode::Recursive,
            DiskWatcherRecursiveMode::NonRecursive => notify::RecursiveMode::NonRecursive,
        }
    }
}

impl DiskWatcherConfig {
    /// Resolves [`Self::recursive_mode`], falling back to a default based on
    /// [`Self::poll_interval`] and the platform.
    fn resolve_recursive_mode(&self) -> DiskWatcherRecursiveMode {
        // macOS and Windows have efficient recursive watchers, so it's best to track the entire
        // directory and filter events to the files we care about. inotify on Linux is
        // non-recursive, so notify-rs's implementation is inefficient; better for us to track it
        // ourselves and only watch the directories we know we care about.
        //
        // See: <https://github.com/vercel/turborepo/pull/4100>
        let platform_has_efficient_recursive_watcher = cfg!(any(
            target_os = "macos",
            target_os = "windows",
            all(target_family = "wasm", target_os = "unknown")
        ));

        // the env var is a debugging escape hatch, so it wins over everything else
        #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
        if let Some(forced) = *FORCED_WATCH_RECURSIVE_MODE {
            return forced;
        }

        if let Some(recursive_mode) = self.recursive_mode {
            recursive_mode
        } else if self.poll_interval.is_some() {
            // `PollWatcher` implements recursive watching by walking the entire subtree on every
            // poll, so watching the fs root recursively would stat every file in the project each
            // interval. Watching non-recursively keeps each poll to the directories we've read.
            DiskWatcherRecursiveMode::NonRecursive
        } else if platform_has_efficient_recursive_watcher {
            DiskWatcherRecursiveMode::Recursive
        } else {
            DiskWatcherRecursiveMode::NonRecursive
        }
    }
}

pub(crate) struct DiskWatcher {
    state: State,
    config: DiskWatcherConfig,
    /// Original ignore configuration, retained so decoded watchers preserve package opt-ins.
    ignored_path_config: Arc<Vec<RcStr>>,
    /// Paths to ignore when watching for file changes
    ignored_paths: Arc<Vec<RcStr>>,
    /// Package name regular expressions that opt dependencies back into watching.
    node_modules_regexes: Option<Arc<RegexSet>>,
}

/// A decoded [`DiskWatcher`] is always stopped. The compiled regex set is reconstructed from the
/// serialized ignored-path configuration.
impl Encode for DiskWatcher {
    fn encode<E: Encoder>(&self, encoder: &mut E) -> Result<(), EncodeError> {
        self.config.encode(encoder)?;
        self.ignored_path_config.as_ref().encode(encoder)
    }
}

impl<Ctx> Decode<Ctx> for DiskWatcher {
    fn decode<D: Decoder<Context = Ctx>>(decoder: &mut D) -> Result<Self, DecodeError> {
        let config = DiskWatcherConfig::decode(decoder)?;
        let ignored_paths = Vec::<RcStr>::decode(decoder)?;
        Ok(Self::new_with_ignored_paths(config, ignored_paths))
    }
}
bincode::impl_borrow_decode!(DiskWatcher);

enum State {
    // Note: Information about if we're a recursive or non-recursive watcher must live outside the
    // `RwLock` to allow us to quickly bail out before calling functions in
    // `non_recursive_helpers`.
    Recursive(RwLock<RecursiveState>),
    NonRecursive(RwLock<NonRecursiveState>),
}

enum StateWriteGuard<'a> {
    Recursive(RwLockWriteGuard<'a, RecursiveState>),
    NonRecursive(RwLockWriteGuard<'a, NonRecursiveState>),
}

impl State {
    fn new_stopped(recursive_mode: DiskWatcherRecursiveMode) -> Self {
        match recursive_mode {
            DiskWatcherRecursiveMode::Recursive => {
                Self::Recursive(RwLock::new(RecursiveState::Stopped))
            }
            DiskWatcherRecursiveMode::NonRecursive => {
                Self::NonRecursive(RwLock::new(NonRecursiveState::Stopped))
            }
        }
    }

    async fn write(&self) -> StateWriteGuard<'_> {
        match self {
            Self::Recursive(state) => StateWriteGuard::Recursive(state.write().await),
            Self::NonRecursive(state) => StateWriteGuard::NonRecursive(state.write().await),
        }
    }

    fn recursive_mode(&self) -> DiskWatcherRecursiveMode {
        match self {
            Self::Recursive(_) => DiskWatcherRecursiveMode::Recursive,
            Self::NonRecursive(_) => DiskWatcherRecursiveMode::NonRecursive,
        }
    }
}

/// Lock-free active token for a WASM `watch_dir` registration.
///
/// The browser OPFS watcher callback runs synchronously on the JS worker thread, where blocking on
/// `DiskWatcher::state` (`tokio::sync::RwLock`) would deadlock. Dropping this guard when
/// `DiskWatcher::stop_watching` transitions state to `Stopped` (or when `DiskWatcher` itself is
/// dropped) atomically deactivates the associated callback without cross-thread locking, and a
/// subsequent `start_watching` mints a fresh `Arc<AtomicBool>` so stale callbacks remain inert.
#[cfg_attr(
    not(all(target_family = "wasm", target_os = "unknown")),
    allow(dead_code)
)]
struct WasmWatchGuard {
    id: u64,
    active: Arc<AtomicBool>,
    unwatched: bool,
}

#[cfg_attr(
    not(all(target_family = "wasm", target_os = "unknown")),
    allow(dead_code)
)]
impl WasmWatchGuard {
    fn new() -> (Self, Arc<AtomicBool>) {
        #[cfg(all(target_family = "wasm", target_os = "unknown"))]
        let id = crate::wasm_fs_offload::next_watch_id();
        #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
        let id = {
            use std::sync::atomic::AtomicU64;
            static NEXT_TEST_WATCH_ID: AtomicU64 = AtomicU64::new(1);
            NEXT_TEST_WATCH_ID.fetch_add(1, Ordering::Relaxed)
        };
        let active = Arc::new(AtomicBool::new(true));
        (
            Self {
                id,
                active: active.clone(),
                unwatched: false,
            },
            active,
        )
    }

    fn id(&self) -> u64 {
        self.id
    }

    async fn stop_and_wait(mut self) {
        self.active.store(false, Ordering::Release);
        self.unwatched = true;
        #[cfg(all(target_family = "wasm", target_os = "unknown"))]
        crate::wasm_fs_offload::unwatch_dir_and_wait(self.id).await;
    }
}

impl Drop for WasmWatchGuard {
    fn drop(&mut self) {
        self.active.store(false, Ordering::Release);
        if !self.unwatched {
            self.unwatched = true;
            #[cfg(all(target_family = "wasm", target_os = "unknown"))]
            crate::wasm_fs_offload::unwatch_dir_detached(self.id);
        }
    }
}

/// Used when the resolved [`DiskWatcherConfig::recursive_mode`] is
/// [`DiskWatcherRecursiveMode::Recursive`] (default on macOS and Windows when not polling).
enum RecursiveState {
    /// Used when [`DiskWatcher::start_watching`] hasn't been called yet or after
    /// [`DiskWatcher::stop_watching`] is called.
    Stopped,
    Watching {
        /// Hold onto the watcher: When this is dropped, it will cause the channel to disconnect
        #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
        _notify_watcher: NotifyWatcher,
        #[cfg(all(target_family = "wasm", target_os = "unknown"))]
        _watch_guard: WasmWatchGuard,
    },
}

/// Used when the resolved [`DiskWatcherConfig::recursive_mode`] is
/// [`DiskWatcherRecursiveMode::NonRecursive`] (default on Linux, and everywhere when polling).
enum NonRecursiveState {
    /// Used when [`DiskWatcher::start_watching`] hasn't been called yet or after
    /// [`DiskWatcher::stop_watching`] is called.
    Stopped,
    Watching(NonRecursiveWatchingState),
}

// split out from the `NonRecursiveState` enum because we want to pass this value around
struct NonRecursiveWatchingState {
    #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
    notify_watcher: NotifyWatcher,
    #[cfg(all(target_family = "wasm", target_os = "unknown"))]
    _watch_guard: WasmWatchGuard,
    /// Keeps track of which directories are currently or were previously watched by
    /// [`Self::notify_watcher`].
    ///
    /// Invariants:
    /// - Never contains `root_path`. A watcher for `root_path` is implicitly set up during
    ///   [`DiskWatcher::start_watching`].
    /// - Contains all parent directories up to `root_path` for every entry.
    watched: BTreeSet<PathBuf>,
}

/// A thin wrapper around [`RecommendedWatcher`] and [`PollWatcher`].
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
enum NotifyWatcher {
    Recommended(RecommendedWatcher),
    Polling(PollWatcher),
}

#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
impl NotifyWatcher {
    fn watch(&mut self, path: &Path, recursive_mode: notify::RecursiveMode) -> notify::Result<()> {
        match self {
            Self::Recommended(watcher) => watcher.watch(path, recursive_mode),
            Self::Polling(watcher) => watcher.watch(path, recursive_mode),
        }
    }
}

#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
mod non_recursive_helpers {
    use super::*;
    use crate::path_map::OrderedPathSetExt;

    /// Called after a rescan in case a previously watched-but-deleted directory was recreated.
    #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
    #[instrument(skip_all, level = "trace")]
    pub async fn restore_all_watched_ignore_errors(
        state: &RwLock<NonRecursiveState>,
        root_path: &Path,
    ) {
        let mut guard = state.write().await;
        let NonRecursiveState::Watching(watching_state) = &mut *guard else {
            return;
        };
        for dir_path in watching_state.watched.iter() {
            // TODO: Report diagnostics if this error happens
            //
            // Don't watch the parents, because those are already included in `self.watched` (so
            // it'd be redundant), but also because this could deadlock, since we'd try to modify
            // `self.watched` while iterating over it (write lock overlapping with a read lock).
            let _ = start_watching_dir(&mut watching_state.notify_watcher, dir_path, root_path);
        }
    }

    /// Called with directories newly found in parent directories we're watching. Restores the
    /// watchers of those we were previously watching (i.e. that are in `watched`), and calls
    /// `on_restored` with each of them. `on_restored` is called while holding the write lock on
    /// `state`, so it must not access `state`.
    #[instrument(skip_all, level = "trace")]
    pub async fn restore_all_if_watched(
        state: &RwLock<NonRecursiveState>,
        dir_paths: FxIndexSet<Box<Path>>,
        root_path: &Path,
        mut on_restored: impl FnMut(Box<Path>),
    ) {
        let needs_restore = |watched: &BTreeSet<PathBuf>, dir_path: &Path| {
            // The root directory is always implicitly watched during `DiskWatcher::start_watching`,
            // we assume it is never deleted and never needs to be restored.
            dir_path != root_path && watched.contains(dir_path)
        };

        // fast path: none of the directories are in `watched`, only take a read lock and bail out
        // early
        {
            let guard = state.read().await;
            let NonRecursiveState::Watching(watching_state) = &*guard else {
                return;
            };
            if !dir_paths
                .iter()
                .any(|dir_path| needs_restore(&watching_state.watched, dir_path))
            {
                return;
            }
        }

        // slow path: re-watch the paths
        let mut guard = state.write().await;
        let NonRecursiveState::Watching(watching_state) = &mut *guard else {
            return;
        };
        for dir_path in dir_paths {
            if needs_restore(&watching_state.watched, &dir_path) {
                // TODO: Report diagnostics if this error happens. Report the path as restored even
                // on errors, in case the watch was partially restored.
                let _ = restore_watched_dir(watching_state, &dir_path, root_path);
                on_restored(dir_path);
            }
        }
    }

    /// Re-watches `dir_path` and any of its children in `watched`.
    fn restore_watched_dir(
        watching_state: &mut NonRecursiveWatchingState,
        dir_path: &Path,
        root_path: &Path,
    ) -> Result<()> {
        // watch the new directory
        start_watching_dir(&mut watching_state.notify_watcher, dir_path, root_path)?;

        // Also try to restore any watchers for children of this directory
        for child_path in watching_state.watched.iter_path_children(dir_path) {
            // Don't watch the parents -- see the comment on `restore_all_watched_ignore_errors`
            start_watching_dir(&mut watching_state.notify_watcher, child_path, root_path)?;
        }
        Ok(())
    }

    /// Called when a file in `dir_path` or `dir_path` itself is read or written. Adds a new watcher
    /// if we're not already watching the directory.
    ///
    /// This should be called *before* reading a file to avoid a race condition.
    #[instrument(skip_all, level = "trace")]
    pub async fn ensure_watched(
        state: &RwLock<NonRecursiveState>,
        dir_path: &Path,
        root_path: &Path,
    ) -> Result<()> {
        // fast path: The root directory is always implicitly watched during
        // `DiskWatcher::start_watching`.
        if dir_path == root_path {
            return Ok(());
        }

        // fast path: the directory is already in `watched`, only take a read lock and bail out
        // early
        {
            let guard = state.read().await;
            let NonRecursiveState::Watching(watching_state) = &*guard else {
                return Ok(());
            };
            if watching_state.watched.contains(dir_path) {
                return Ok(());
            }
        }

        // slow path: watch the path
        let mut guard = state.write().await;
        let NonRecursiveState::Watching(watching_state) = &mut *guard else {
            return Ok(());
        };
        if watching_state.watched.insert(dir_path.to_path_buf()) {
            start_watching_dir_and_parents(watching_state, dir_path, root_path)?;
        }
        Ok(())
    }

    /// Private helper, assumes that `dir_path` has already been added to
    /// [`NonRecursiveWatchingState::watched`].
    ///
    /// This does not watch any of the parent directories. For that, use
    /// [`start_watching_dir_and_parents`]. Use this method when iterating over previously-watched
    /// values in `self.watching`.
    #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
    fn start_watching_dir(
        notify_watcher: &mut NotifyWatcher,
        dir_path: &Path,
        root_path: &Path,
    ) -> Result<()> {
        debug_assert_ne!(dir_path, root_path);

        normalize_watch_result(
            notify_watcher.watch(dir_path, notify::RecursiveMode::NonRecursive),
            dir_path,
        )
    }

    fn normalize_watch_result(result: notify::Result<()>, dir_path: &Path) -> Result<()> {
        match result {
            Ok(())
            | Err(notify::Error {
                // The path was probably deleted before we could process the event, but the parent
                // should still be watched. The codepaths that care about this either call
                // `start_watching_dir_and_parents` or handle the parents themselves.
                kind: notify::ErrorKind::PathNotFound,
                ..
            }) => Ok(()),
            Err(notify::Error {
                kind: notify::ErrorKind::Io(err),
                ..
            }) if err.kind() == std::io::ErrorKind::InvalidFilename => {
                // Resolution may probe impossible paths. Treat them as missing, just like
                // DiskFileSystem reads, rather than failing before the read can return NotFound.
                Ok(())
            }
            Err(err) => Err(err).with_context(|| format!("Unable to watch {}", dir_path.display())),
        }
    }

    /// Private helper, assumes that `dir_path` has already been added to
    /// [`NonRecursiveWatchingState::watched`].
    ///
    /// Watches the given `dir_path` and every parent up to `root_path`. Parents must be recursively
    /// watched in case any of them change:
    /// <https://docs.rs/notify/latest/notify/#parent-folder-deletion>
    #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
    fn start_watching_dir_and_parents(
        state: &mut NonRecursiveWatchingState,
        dir_path: &Path,
        root_path: &Path,
    ) -> Result<()> {
        let mut found_watched_ancestor = false;

        // NOTE: `Path::ancestors` yields ancestors from longest to shortest path.
        let dir_and_ancestor_paths: Vec<_> = [dir_path]
            .into_iter()
            .chain(
                dir_path
                    .ancestors()
                    // skip: `ancestors` includes `dir_path` itself, as well as the ancestors, but
                    // we only want to apply the `take_while` check to parents
                    .skip(1)
                    .take_while(|p| {
                        found_watched_ancestor = *p == root_path || state.watched.contains(*p);
                        !found_watched_ancestor
                    }),
            )
            .collect();

        if !found_watched_ancestor {
            // this should never happen, as we should eventually hit the `root_path`
            anyhow::bail!(
                "failed to find the fs root of {root_path:?} while watching {dir_path:?}"
            );
        }

        // Reverse the iterator: We want to start closest to the root and work towards `dir_path`
        // (opposite of `Path::ancestors`), to avoid a potential race condition if directories are
        // removed and re-added before we've watched their parent.
        for path in dir_and_ancestor_paths.into_iter().rev() {
            // this will silently ignore if the path is not found, expecting that we've watched the
            // parent directory
            start_watching_dir(&mut state.notify_watcher, path, root_path)?;
            state.watched.insert(path.to_owned());
        }

        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use std::{io, path::Path};

        use super::normalize_watch_result;

        #[test]
        fn accepts_success_and_missing_paths() {
            let path = Path::new("project/missing");

            assert!(normalize_watch_result(Ok(()), path).is_ok());
            assert!(normalize_watch_result(Err(notify::Error::path_not_found()), path).is_ok());
        }

        #[test]
        fn ignores_invalid_filenames() {
            let path = Path::new("project/invalid");
            let error = notify::Error::io(io::ErrorKind::InvalidFilename.into());

            assert!(normalize_watch_result(Err(error), path).is_ok());
        }

        #[test]
        fn reports_other_watch_errors() {
            let path = Path::new("project/watched");

            for error in [
                notify::Error::io(io::ErrorKind::PermissionDenied.into()),
                notify::Error::io(io::ErrorKind::NotFound.into()),
                notify::Error::io(io::ErrorKind::NotADirectory.into()),
                notify::Error::io(io::Error::other("watch I/O failure")),
                notify::Error::new(notify::ErrorKind::MaxFilesWatch),
                notify::Error::generic("watch backend failure"),
            ] {
                let message = error.to_string();
                let error = normalize_watch_result(Err(error), path)
                    .expect_err("watch errors must be reported");

                assert_eq!(
                    error.to_string(),
                    format!("Unable to watch {}", path.display())
                );
                assert_eq!(
                    error
                        .downcast_ref::<notify::Error>()
                        .expect("the original notify error must be preserved")
                        .to_string(),
                    message
                );
            }
        }
    }
}

impl DiskWatcher {
    pub fn new(config: DiskWatcherConfig) -> Self {
        Self::new_with_ignored_paths(config, vec![])
    }

    /// Creates a watcher with ignored path components. Entries prefixed with
    /// `!node_modules/` are package-name regular expressions that opt dependencies back in.
    pub fn new_with_ignored_paths(config: DiskWatcherConfig, ignored_paths: Vec<RcStr>) -> Self {
        assert!(
            config.extended_batch_delay_duration >= config.batch_delay,
            "extended_batch_delay_duration must be at least batch_delay"
        );

        const NODE_MODULES_NEGATED_REGEX_PREFIX: &str = "!node_modules/";

        let mut paths = Vec::with_capacity(ignored_paths.len());
        let mut node_modules_regexes = Vec::new();
        for ignored in &ignored_paths {
            if let Some(pattern) = ignored.strip_prefix(NODE_MODULES_NEGATED_REGEX_PREFIX) {
                node_modules_regexes.push(RcStr::from(pattern));
            } else {
                paths.push(ignored.clone());
            }
        }

        let node_modules_regexes = if node_modules_regexes.is_empty() {
            None
        } else {
            RegexSet::new(node_modules_regexes.iter().map(RcStr::as_str))
                .ok()
                .map(Arc::new)
        };

        Self {
            state: State::new_stopped(config.resolve_recursive_mode()),
            config,
            ignored_path_config: Arc::new(ignored_paths),
            ignored_paths: Arc::new(paths),
            node_modules_regexes,
        }
    }

    /// Check if a path should be ignored based on configured ignore patterns
    fn should_ignore_path(&self, path: &Path) -> bool {
        should_ignore_path(
            path,
            &self.ignored_paths,
            self.node_modules_regexes.as_deref(),
        )
    }

    fn filter_event(&self, event: Event, root_path: &Path) -> Option<Event> {
        filter_event_paths(event, |path| {
            let path = if self.config.ignore_paths_relative_to_root {
                path.strip_prefix(root_path).unwrap_or(path)
            } else {
                path
            };
            self.should_ignore_path(path)
        })
    }

    #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
    pub async fn start_watching<FsApi: DiskFileSystemWatcherApi>(fs: Arc<FsApi>) -> Result<()> {
        let watcher: &Self = fs.watcher();

        // read in the turbo-task context and before acquiring the lock
        let extended_batch_delay_matcher = match watcher.config.extended_batch_delay_matcher {
            Some(matcher) => Some(matcher.into_trait_ref().await?),
            None => None,
        };

        let state_guard = watcher.state.write().await;

        // bail out if we're already watching
        if let StateWriteGuard::Recursive(guard) = &state_guard
            && matches!(**guard, RecursiveState::Watching { .. })
        {
            return Ok(());
        } else if let StateWriteGuard::NonRecursive(guard) = &state_guard
            && matches!(**guard, NonRecursiveState::Watching(..))
        {
            return Ok(());
        }

        // Create a channel to receive the events.
        let (tx, rx) = channel();
        // Create a watcher object, delivering debounced events.
        // The notification back-end is selected based on the platform.
        let config = Config::default();
        // we should track and invalidate each part of a symlink chain ourselves in
        // turbo-tasks-fs
        let config = config.with_follow_symlinks(false);

        let mut notify_watcher = if let Some(poll_interval) = watcher.config.poll_interval {
            let config = config.with_poll_interval(poll_interval);
            NotifyWatcher::Polling(PollWatcher::new(tx, config)?)
        } else {
            NotifyWatcher::Recommended(RecommendedWatcher::new(tx, config)?)
        };

        // TOCTOU: we must watch `root_path` before calling any invalidators and setting up the
        // watchers in their associated functions
        let root_path = fs.root_path();
        notify_watcher.watch(
            root_path,
            notify::RecursiveMode::from(watcher.state.recursive_mode()),
        )?;

        // We need to invalidate all reads or writes that happened before watching. As a
        // side-effect, this will call `ensure_watched` again, setting up any watchers needed.
        //
        // Best is to start_watching before starting to read
        if watcher.config.report_invalidation_reason {
            let name = fs.name().clone();
            fs.invalidate_all_with_reason(|path| WatchStart {
                name: name.clone(),
                // this path is just used for display purposes
                path: RcStr::from(path.to_string_lossy()),
            });
        } else {
            fs.invalidate_all();
        }

        spawn_thread({
            let fs = fs.clone();
            move || Self::watch_thread(fs, rx, extended_batch_delay_matcher)
        });

        // Updating `self.state` is done last. If we panic while setting up the watcher, it'll
        // stay in the `Stopped` state.
        match state_guard {
            StateWriteGuard::Recursive(mut recursive) => {
                *recursive = RecursiveState::Watching {
                    _notify_watcher: notify_watcher,
                }
            }
            StateWriteGuard::NonRecursive(mut non_recursive) => {
                *non_recursive = NonRecursiveState::Watching(NonRecursiveWatchingState {
                    notify_watcher,
                    watched: BTreeSet::new(),
                })
            }
        };

        Ok(())
    }

    #[cfg(all(target_family = "wasm", target_os = "unknown"))]
    pub(crate) async fn start_watching<FsApi: DiskFileSystemWatcherApi>(
        fs: Arc<FsApi>,
    ) -> Result<()> {
        use crate::{invalidation::WatchStart, wasm_fs_offload};

        let watcher = fs.watcher();
        let state_guard = watcher.state.write().await;
        if let StateWriteGuard::Recursive(guard) = &state_guard
            && matches!(**guard, RecursiveState::Watching { .. })
        {
            return Ok(());
        } else if let StateWriteGuard::NonRecursive(guard) = &state_guard
            && matches!(**guard, NonRecursiveState::Watching(..))
        {
            return Ok(());
        }

        let root_path = fs.root_path().to_path_buf();
        let recursive_mode = watcher.state.recursive_mode();
        let report_invalidation_reason = watcher.config.report_invalidation_reason;
        let (watch_guard, active) = WasmWatchGuard::new();
        let callback_fs = fs.clone();
        wasm_fs_offload::watch_dir(watch_guard.id(), &root_path, true, move |event| {
            if !active.load(Ordering::Acquire) {
                return;
            }
            let Some(event) = callback_fs
                .watcher()
                .filter_event(event, callback_fs.root_path())
                .and_then(|event| {
                    filter_event_paths(event, |path| callback_fs.is_sys_path_denied(path))
                })
            else {
                return;
            };

            let mut batch = BatchedInvalidations::new(recursive_mode, false);
            if !batch.add_event(
                event,
                callback_fs.invalidator_map(),
                callback_fs.dir_invalidator_map(),
                callback_fs.metadata_invalidator_map(),
            ) {
                return;
            }

            if !active.load(Ordering::Acquire) {
                return;
            }
            let Some(turbo_tasks) = callback_fs.turbo_tasks() else {
                // TurboTasks was dropped, stop watching
                return;
            };
            let _guard = callback_fs.tokio_handle().enter();
            // `invalidation_lock.blocking_write()` hangs in the browser wasm runtime. The
            // OPFS callback executes the shared batch directly instead.
            let mut invalidators = Vec::new();
            let mut changed_paths: Vec<PathBuf> = Vec::new();
            batch.execute(
                callback_fs.invalidator_map(),
                callback_fs.dir_invalidator_map(),
                callback_fs.metadata_invalidator_map(),
                |invalidation_reason_path, invalidator| {
                    invalidators.push(invalidator);
                    if changed_paths.last().map(|p| p.as_path()) != Some(invalidation_reason_path) {
                        changed_paths.push(invalidation_reason_path.to_path_buf());
                    }
                },
            );
            invalidate(
                &*callback_fs,
                &*turbo_tasks,
                report_invalidation_reason,
                &changed_paths,
                invalidators,
            );
        })
        .await?;

        // Invalidate reads/writes that occurred before the watcher became active so we do not
        // miss filesystem events in the startup window.
        if report_invalidation_reason {
            let name = fs.name().clone();
            fs.invalidate_all_with_reason(|path| WatchStart {
                name: name.clone(),
                path: RcStr::from(path.to_string_lossy()),
            });
        } else {
            fs.invalidate_all();
        }

        match state_guard {
            StateWriteGuard::Recursive(mut recursive) => {
                *recursive = RecursiveState::Watching {
                    _watch_guard: watch_guard,
                };
            }
            StateWriteGuard::NonRecursive(mut non_recursive) => {
                *non_recursive = NonRecursiveState::Watching(NonRecursiveWatchingState {
                    _watch_guard: watch_guard,
                    watched: BTreeSet::new(),
                });
            }
        }

        Ok(())
    }

    pub async fn stop_watching(&self) {
        #[cfg(all(target_family = "wasm", target_os = "unknown"))]
        let mut wasm_guard = None;
        match &self.state {
            State::Recursive(state) => {
                let prev = std::mem::replace(&mut *state.write().await, RecursiveState::Stopped);
                #[cfg(all(target_family = "wasm", target_os = "unknown"))]
                if let RecursiveState::Watching { _watch_guard } = prev {
                    wasm_guard = Some(_watch_guard);
                }
                #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
                drop(prev);
            }
            State::NonRecursive(state) => {
                let prev = std::mem::replace(&mut *state.write().await, NonRecursiveState::Stopped);
                #[cfg(all(target_family = "wasm", target_os = "unknown"))]
                if let NonRecursiveState::Watching(NonRecursiveWatchingState {
                    _watch_guard, ..
                }) = prev
                {
                    wasm_guard = Some(_watch_guard);
                }
                #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
                drop(prev);
            }
        }
        #[cfg(all(target_family = "wasm", target_os = "unknown"))]
        if let Some(guard) = wasm_guard {
            guard.stop_and_wait().await;
        }
        // thread will detect the stop because the channel is disconnected when `NotifyWatcher` is
        // dropped
    }

    /// Internal thread that processes the events from the watcher
    /// and invalidates the cache.
    ///
    /// Should only be called once from `start_watching`.
    #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
    fn watch_thread<FsApi: DiskFileSystemWatcherApi>(
        fs: Arc<FsApi>,
        rx: Receiver<notify::Result<notify::Event>>,
        extended_batch_delay_matcher: Option<TraitRef<Box<dyn DiskWatcherPathMatcher>>>,
    ) {
        let watcher: &Self = fs.watcher();
        let config = &watcher.config;
        let report_invalidation_reason = config.report_invalidation_reason;
        let mut batch = BatchedInvalidations::new(
            watcher.state.recursive_mode(),
            config.poll_interval.is_some(),
        );
        let mut schedule = BatchSchedule::new(config);

        'outer: loop {
            loop {
                match schedule.recv_event(&rx, &*fs, &batch) {
                    Ok(Ok(event)) => {
                        // TODO: We might benefit from some user-facing diagnostics if it rescans
                        // occur frequently (i.e. more than X times in Y minutes)
                        //
                        // You can test rescans on Linux by reducing the inotify queue to something
                        // really small:
                        //
                        // ```
                        // echo 3 | sudo tee /proc/sys/fs/inotify/max_queued_events
                        // ```
                        if event.need_rescan() {
                            let _lock = fs.invalidation_lock().blocking_write();

                            // flush the whole mpsc queue, we're about to rescan, we don't need to
                            // process any other update events that have already happened
                            while rx.try_recv().is_ok() {}

                            if let State::NonRecursive(non_recursive) = &watcher.state {
                                // we can't narrow this down to a smaller set of paths: Rescan
                                // events (at least when tested on
                                // Linux) come with no `paths`, and we use
                                // only one global `notify::Watcher` instance.
                                //
                                // TODO: Report diagnostics if an error happens
                                fs.tokio_handle().block_on(
                                    non_recursive_helpers::restore_all_watched_ignore_errors(
                                        non_recursive,
                                        fs.root_path(),
                                    ),
                                );
                            }

                            if report_invalidation_reason {
                                fs.invalidate_all_with_reason(|path| InvalidateRescan {
                                    // this path is just used for display purposes
                                    path: RcStr::from(path.to_string_lossy()),
                                });
                            } else {
                                fs.invalidate_all();
                            }

                            // no need to process the rest of the batch as we just
                            // invalidated everything
                            batch.clear();
                            schedule.reset();
                            break;
                        }

                        let Some(event) = watcher.filter_event(event, fs.root_path()) else {
                            continue;
                        };

                        // Any event that contributes to the batch keeps it open for another
                        // `batch_delay`. A path matching `extended_batch_delay_matcher` (e.g. a
                        // package-manager install target) keeps it open for
                        // `extended_batch_delay_duration` instead.
                        let mut delay = config.batch_delay;
                        if let Some(matcher) = &extended_batch_delay_matcher
                            && event.paths.iter().any(|path| matcher.match_path(path))
                        {
                            delay = delay.max(config.extended_batch_delay_duration);
                        }
                        if batch.add_event(
                            event,
                            fs.invalidator_map(),
                            fs.dir_invalidator_map(),
                            fs.metadata_invalidator_map(),
                        ) {
                            schedule.extend(delay);
                        } else if !batch.has_pending_invalidations() && batch.has_new_paths() {
                            // No batch is pending, so `recv_event` would wait for the next event,
                            // but newly created directories may still need their watches restored.
                            // Flush right away, as a dependent task could re-read them at any time.
                            break;
                        }
                    }
                    // Error raised by notify watcher itself
                    Ok(Err(notify::Error { kind, paths })) => {
                        // A path removed while the watcher was scanning it is expected (e.g.
                        // `PollWatcher` walking a tree that is being deleted), so don't report
                        // it. The invalidation below still covers it.
                        if !is_not_found_error(&kind) {
                            eprintln!("watch error ({paths:?}): {kind:?} ");
                        }

                        batch.add_error(paths, fs.root_path());
                        schedule.extend(config.batch_delay);
                    }
                    Err(RecvTimeoutError::Timeout) => {
                        // the batch is complete: break out to invalidate the collected paths.
                        break;
                    }
                    Err(RecvTimeoutError::Disconnected) => {
                        // Sender has been disconnected, which means DiskFileSystem has been dropped
                        // exit thread
                        break 'outer;
                    }
                }
            }

            // We need to start watching first before invalidating the changed paths...
            // This is only needed on platforms we don't do recursive watching on.
            if let State::NonRecursive(non_recursive) = &watcher.state
                && batch.has_new_paths()
            {
                let new_paths = batch.take_new_paths();
                // A read registered after a directory was created, but before its watch was
                // restored, took `ensure_watched`'s fast path without a live watch, and could have
                // missed changes made in the meantime. Now that the watch is live, invalidate
                // everything under the restored paths, even if they didn't affect any tracked read
                // when the event arrived.
                fs.tokio_handle()
                    .block_on(non_recursive_helpers::restore_all_if_watched(
                        non_recursive,
                        new_paths,
                        fs.root_path(),
                        |path| batch.mark_restored_path(path),
                    ));
            }
            if !batch.has_pending_invalidations() {
                batch.clear();
                continue;
            }

            let Some(turbo_tasks) = fs.turbo_tasks() else {
                // TurboTasks was dropped, stop watching
                break 'outer;
            };
            let _guard = fs.tokio_handle().enter();

            let _lock = fs.invalidation_lock().blocking_write();
            // All invalidators of the batch are invalidated together, with one reason per path.
            let mut invalidators = Vec::new();
            // The changed paths, for the span and (when enabled) the invalidation reasons.
            let mut changed_paths: Vec<PathBuf> = Vec::new();
            batch.execute(
                fs.invalidator_map(),
                fs.dir_invalidator_map(),
                fs.metadata_invalidator_map(),
                |invalidation_reason_path, invalidator| {
                    invalidators.push(invalidator);
                    if changed_paths.last().map(|p| p.as_path()) != Some(invalidation_reason_path) {
                        changed_paths.push(invalidation_reason_path.to_path_buf());
                    }
                },
            );
            invalidate(
                &*fs,
                &*turbo_tasks,
                report_invalidation_reason,
                &changed_paths,
                invalidators,
            );
        }
    }

    pub async fn ensure_watched_file(&self, path: &Path, root_path: &Path) -> Result<()> {
        // Watch the parent directory instead of the specified file, since directories also track
        // their immediate children (even in non-recursive mode), and we need to watch all the
        // parents anyways.
        #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
        if let State::NonRecursive(non_recursive) = &self.state
            && let Some(dir_path) = path.parent()
        {
            non_recursive_helpers::ensure_watched(non_recursive, dir_path, root_path).await?;
        }
        Ok(())
    }

    pub async fn ensure_watched_dir(&self, dir_path: &Path, root_path: &Path) -> Result<()> {
        #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
        if let State::NonRecursive(non_recursive) = &self.state {
            non_recursive_helpers::ensure_watched(non_recursive, dir_path, root_path).await?;
        }
        Ok(())
    }
}

bitflags! {
    /// Describes how a single path in a [`BatchedInvalidations`] should be invalidated. A path may
    /// carry any combination of these (accumulated across the events in a batch).
    struct InvalidationFlags: u8 {
        /// Invalidate exactly this path in the file-content invalidator map.
        const PATH = 1 << 0;
        /// Invalidate exactly this path in the directory-listing invalidator map.
        const PATH_DIR = 1 << 1;
        /// Invalidate this path and all of its children in the file-content invalidator map.
        const PATH_AND_CHILDREN = 1 << 2;
        /// Invalidate this path and all of its children in the directory-listing invalidator map.
        const PATH_AND_CHILDREN_DIR = 1 << 3;
        /// Invalidate metadata readers of exactly this path.
        const PATH_METADATA = 1 << 4;
    }
}

/// A set of deferred invalidations. Because one or more files may be updated many times in quick
/// succession, we don't want to perform invalidations until we think the filesystem has settled.
///
/// This avoids reading partially-written files which might generate transient errors, and reduces
/// CPU and memory usage by producing less wasted work.
///
/// Paths to invalidate are stored once in a flag-keyed map, with a set of [`InvalidationFlags`]
/// describing what needs to happen for each. Newly created paths are tracked separately because
/// their watches must be restored even when they don't affect any tracked read.
struct BatchedInvalidations {
    paths: FxIndexMap<Box<Path>, InvalidationFlags>,
    /// The most recently updated entry in [`Self::paths`].
    last_updated_index: Option<usize>,
    /// Newly-created paths in this batch, including ones that don't affect any tracked read. In
    /// non-recursive watching mode, these must have their watches (re-)established before
    /// [`Self::execute`] is called (see the note there). Stored as [`None`] in recursive mode.
    ///
    /// Kept separately from [`Self::paths`], because it also includes paths that don't affect any
    /// tracked read: a recreated directory must get its watch back even if nothing currently
    /// depends on it, as a dependent task may re-read it later (and then wouldn't watch it again).
    new_paths: Option<FxIndexSet<Box<Path>>>,
    /// Whether events are coming from [`PollWatcher`] instead of [`RecommendedWatcher`], which
    /// changes how a file content change is reported. See [`Self::is_content_change`].
    polling: bool,
}

impl BatchedInvalidations {
    fn new(recursive_mode: DiskWatcherRecursiveMode, polling: bool) -> Self {
        Self {
            paths: FxIndexMap::default(),
            last_updated_index: None,
            new_paths: match recursive_mode {
                DiskWatcherRecursiveMode::NonRecursive => Some(FxIndexSet::default()),
                DiskWatcherRecursiveMode::Recursive => None,
            },
            polling,
        }
    }

    /// Whether a [`ModifyKind::Metadata`] event means the file's *contents* changed.
    ///
    /// Some backends don't report content changes as [`ModifyKind::Data`] at all, so we have to
    /// treat one specific metadata change per backend as a content change. Accepting these
    /// unconditionally would mean invalidating on every `chmod`/`touch` on the backends that do
    /// report `Data` properly.
    fn is_content_change(&self, kind: MetadataKind) -> bool {
        match kind {
            // `PollWatcher` detects changes by comparing mtimes, so a content change surfaces as a
            // write-time change. It only emits `Data` when `Config::with_compare_contents` is
            // enabled, which we don't do because hashing every watched file is too expensive.
            MetadataKind::WriteTime => self.polling,
            // fsevents does not always emit `kFSEventStreamEventFlagItemModified` for a content
            // change; sometimes it only emits `kFSEventStreamEventFlagItemInodeMetaMod`, which
            // notify maps to `MetadataKind::Any`. This causes redundant invalidations, but it's the
            // only way to reliably detect content changes there. Fix for PACK-2437.
            //
            // libuv does the same thing to trigger `UV_CHANGES`:
            // https://github.com/libuv/libuv/commit/73cf3600d75a5884b890a1a94048b8f3f9c66876
            //
            // inotify and ReadDirectoryChangesW both report content changes on their own, so
            // `MetadataKind::Any` there only ever means an actual attribute change.
            MetadataKind::Any => cfg!(target_os = "macos"),
            _ => false,
        }
    }

    fn clear(&mut self) {
        self.paths.clear();
        self.last_updated_index = None;
        if let Some(new_paths) = &mut self.new_paths {
            new_paths.clear();
        }
    }

    fn has_new_paths(&self) -> bool {
        self.new_paths.as_ref().is_some_and(|p| !p.is_empty())
    }

    /// Takes the newly-created paths out of the batch, leaving it without any. Always empty in
    /// recursive mode.
    fn take_new_paths(&mut self) -> FxIndexSet<Box<Path>> {
        self.new_paths
            .as_mut()
            .map(std::mem::take)
            .unwrap_or_default()
    }

    /// Adds a recursive invalidation for a path whose watch was just restored. See
    /// [`DiskWatcher::watch_thread`].
    fn mark_restored_path(&mut self, path: Box<Path>) {
        self.mark(
            Cow::Owned(path.into_path_buf()),
            InvalidationFlags::PATH_AND_CHILDREN | InvalidationFlags::PATH_AND_CHILDREN_DIR,
        );
    }

    /// Whether the batch contains any paths to invalidate, i.e. whether a flush is pending.
    fn has_pending_invalidations(&self) -> bool {
        !self.paths.is_empty()
    }

    /// Records `path` as newly-created so its watch can be (re-)established, regardless of whether
    /// it affects any tracked read. No-op in recursive watching mode.
    fn mark_new_path(&mut self, path: &Path) {
        if let Some(new_paths) = &mut self.new_paths
            && !new_paths.contains(path)
        {
            new_paths.insert(Box::from(path));
        }
    }

    /// Sets the `flags` for `path`. Returns the index that was modified.
    fn mark(&mut self, path: Cow<'_, Path>, flags: InvalidationFlags) -> usize {
        match self.paths.raw_entry_mut_v1().from_key(path.as_ref()) {
            RawEntryMut::Occupied(mut entry) => {
                *entry.get_mut() |= flags;
                entry.index()
            }
            RawEntryMut::Vacant(entry) => {
                let index = entry.index();
                entry.insert(path.into_owned().into_boxed_path(), flags);
                index
            }
        }
    }

    fn last_updated_path(&self) -> Option<&Path> {
        self.last_updated_index
            .and_then(|index| self.paths.get_index(index))
            .map(|(path, _)| &**path)
    }

    fn mark_parent_dir(&mut self, path: &Path) {
        if let Some(parent) = path.parent() {
            self.mark(
                Cow::Borrowed(parent),
                InvalidationFlags::PATH_DIR | InvalidationFlags::PATH_METADATA,
            );
        }
    }

    /// Updates the batch to contain updated paths from the given event. Does not perform any
    /// invalidations.
    ///
    /// Returns whether the event contributed any paths affecting tracked reads. Newly created paths
    /// are recorded in [`Self::new_paths`] either way.
    #[must_use]
    fn add_event(
        &mut self,
        event: Event,
        invalidator_map: &InvalidatorMap,
        dir_invalidator_map: &InvalidatorMap,
        metadata_invalidator_map: &InvalidatorMap,
    ) -> bool {
        // if we need to lock an invalidator map, hold and cache the guard for the whole event
        let invalidator_map_guard = LazyCell::new(|| invalidator_map.lock().unwrap());
        let dir_invalidator_map_guard = LazyCell::new(|| dir_invalidator_map.lock().unwrap());
        let metadata_invalidator_map_guard =
            LazyCell::new(|| metadata_invalidator_map.lock().unwrap());

        // If this path has no reader, we should not add it to the batch, and we should not extend
        // the batch schedule. This function is best-effort and marks some events as relevant that
        // will no-op.
        let is_relevant = |batch: &Self, path: &Path, parent: Option<&Path>, recursive: bool| {
            // fast-path: The path is already in the batch, assume it is relevant.
            if batch.paths.contains_key(path) {
                return true;
            }
            // slow-path: Lock the invalidator maps, and see if they contain the path or the parent
            // (some events invalidate the parent directory)
            invalidator_map_guard.contains_key(path)
                || dir_invalidator_map_guard.contains_key(path)
                || metadata_invalidator_map_guard.contains_key(path)
                || parent.is_some_and(|parent| dir_invalidator_map_guard.contains_key(parent))
                || parent.is_some_and(|parent| metadata_invalidator_map_guard.contains_key(parent))
                || (recursive
                    && (invalidator_map_guard.contains_path_or_children(path)
                        || dir_invalidator_map_guard.contains_path_or_children(path)
                        || metadata_invalidator_map_guard.contains_path_or_children(path)))
        };

        let paths = event.paths;
        let mut last_updated_index = None;
        match event.kind {
            EventKind::Modify(ModifyKind::Data(_)) => {
                for path in paths {
                    if is_relevant(self, &path, None, false) {
                        last_updated_index =
                            Some(self.mark(Cow::Owned(path), InvalidationFlags::PATH));
                    }
                }
            }
            // Some backends (fsevents, polling) can report metadata events for file content changes
            EventKind::Modify(ModifyKind::Metadata(kind)) if self.is_content_change(kind) => {
                for path in paths {
                    if is_relevant(self, &path, None, false) {
                        last_updated_index =
                            Some(self.mark(Cow::Owned(path), InvalidationFlags::PATH));
                    }
                }
            }
            EventKind::Modify(ModifyKind::Metadata(_)) => {
                for path in paths {
                    if metadata_invalidator_map_guard.contains_key(path.as_path()) {
                        last_updated_index =
                            Some(self.mark(Cow::Owned(path), InvalidationFlags::PATH_METADATA));
                    }
                }
            }
            EventKind::Create(_) => {
                for path in paths {
                    self.mark_new_path(&path);
                    if !is_relevant(self, &path, path.parent(), true) {
                        continue;
                    }
                    self.mark_parent_dir(&path);
                    last_updated_index = Some(self.mark(
                        Cow::Owned(path),
                        InvalidationFlags::PATH_AND_CHILDREN
                            | InvalidationFlags::PATH_AND_CHILDREN_DIR,
                    ));
                }
            }
            EventKind::Remove(_) => {
                for path in paths {
                    if !is_relevant(self, &path, path.parent(), true) {
                        continue;
                    }
                    self.mark_parent_dir(&path);
                    last_updated_index = Some(self.mark(
                        Cow::Owned(path),
                        InvalidationFlags::PATH_AND_CHILDREN
                            | InvalidationFlags::PATH_AND_CHILDREN_DIR,
                    ));
                }
            }
            // A single event emitted with both the `From` and `To` paths.
            EventKind::Modify(ModifyKind::Name(RenameMode::Both)) => {
                let [source, destination] = <[PathBuf; 2]>::try_from(paths)
                    .expect("RenameMode::Both event must contain exactly two paths");

                if is_relevant(self, &source, source.parent(), true) {
                    self.mark_parent_dir(&source);
                    last_updated_index =
                        Some(self.mark(Cow::Owned(source), InvalidationFlags::PATH_AND_CHILDREN));
                }

                self.mark_new_path(&destination);
                if is_relevant(self, &destination, destination.parent(), true) {
                    self.mark_parent_dir(&destination);
                    last_updated_index = Some(self.mark(
                        Cow::Owned(destination),
                        InvalidationFlags::PATH_AND_CHILDREN,
                    ));
                }
            }
            // We expect `RenameMode::Both` to cover most of the cases we need to invalidate,
            // but we also check other RenameModes to cover cases where notify couldn't match the
            // two rename events.
            EventKind::Any | EventKind::Modify(ModifyKind::Any | ModifyKind::Name(..)) => {
                for path in paths {
                    if !is_relevant(self, &path, path.parent(), true) {
                        continue;
                    }
                    self.mark_parent_dir(&path);
                    last_updated_index = Some(self.mark(
                        Cow::Owned(path),
                        InvalidationFlags::PATH_AND_CHILDREN
                            | InvalidationFlags::PATH_AND_CHILDREN_DIR,
                    ));
                }
            }
            EventKind::Modify(ModifyKind::Other) | EventKind::Access(_) | EventKind::Other => {}
        }
        if let Some(index) = last_updated_index {
            self.last_updated_index = Some(index);
            true
        } else {
            false
        }
    }

    /// Updates the batch to invalidate paths associated with a watcher error.
    fn add_error(&mut self, paths: Vec<PathBuf>, root_path: &Path) {
        let flags = InvalidationFlags::PATH_AND_CHILDREN | InvalidationFlags::PATH_AND_CHILDREN_DIR;
        if paths.is_empty() {
            self.last_updated_index = Some(self.mark(Cow::Borrowed(root_path), flags));
        } else {
            for path in paths {
                self.last_updated_index = Some(self.mark(Cow::Owned(path), flags));
            }
        }
    }

    /// Performs all batched invalidations, calling `invalidate` once for each `(path, invalidator)`
    /// pair that needs to be invalidated, then clears the batch.
    ///
    /// In non-recursive watching mode, [`Self::new_paths`] must be processed (to (re-)establish
    /// watches) *before* calling this.
    ///
    /// For each path, a recursive invalidation subsumes an exact one, as
    /// [`extract_path_with_children`][OrderedPathMapExt::extract_path_with_children] removes the
    /// path itself in addition to its children.
    fn execute(
        &mut self,
        invalidator_map: &InvalidatorMap,
        dir_invalidator_map: &InvalidatorMap,
        metadata_invalidator_map: &InvalidatorMap,
        mut invalidate: impl FnMut(&Path, Invalidator),
    ) {
        for (map, exact_flag, recursive_flag) in [
            (
                invalidator_map,
                InvalidationFlags::PATH,
                InvalidationFlags::PATH_AND_CHILDREN,
            ),
            (
                dir_invalidator_map,
                InvalidationFlags::PATH_DIR,
                InvalidationFlags::PATH_AND_CHILDREN_DIR,
            ),
            (
                metadata_invalidator_map,
                InvalidationFlags::PATH | InvalidationFlags::PATH_METADATA,
                InvalidationFlags::PATH_AND_CHILDREN,
            ),
        ] {
            let mut map = map.lock().unwrap();
            for (path, flags) in &self.paths {
                if flags.contains(recursive_flag) {
                    for (_, invalidators) in map.extract_path_with_children(path) {
                        for invalidator in invalidators {
                            invalidate(path, invalidator);
                        }
                    }
                } else if flags.intersects(exact_flag)
                    && let Some(invalidators) = map.remove(&**path)
                {
                    for invalidator in invalidators {
                        invalidate(path, invalidator);
                    }
                }
            }
        }
        self.clear();
    }
}

/// The maximum number of paths listed in the `file change` span.
const MAX_SPAN_PATHS: usize = 20;

/// Formats paths for the `file change` span: comma separated, at most [`MAX_SPAN_PATHS`], with
/// `, ... (N more paths)` appended when there are more.
struct SpanPaths<'a>(&'a [PathBuf]);

impl std::fmt::Display for SpanPaths<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (index, path) in self.0.iter().take(MAX_SPAN_PATHS).enumerate() {
            if index > 0 {
                f.write_str(", ")?;
            }
            write!(f, "{}", path.display())?;
        }
        if self.0.len() > MAX_SPAN_PATHS {
            write!(f, ", ... ({} more paths)", self.0.len() - MAX_SPAN_PATHS)?;
        }
        Ok(())
    }
}

/// Removes ignored paths from an event and preserves the rename invariant expected by
/// [`BatchedInvalidations::add_event`]. A `RenameMode::Both` event may cross an ignored-path
/// boundary, leaving only one visible endpoint. Treat that as an unmatched rename so the visible
/// path and its children are still invalidated instead of panicking on the missing endpoint.
fn filter_event_paths(
    mut event: Event,
    mut should_ignore: impl FnMut(&Path) -> bool,
) -> Option<Event> {
    event.paths.retain(|path| !should_ignore(path));
    if event.paths.is_empty() {
        return None;
    }
    if matches!(
        event.kind,
        EventKind::Modify(ModifyKind::Name(RenameMode::Both))
    ) && event.paths.len() != 2
    {
        event.kind = EventKind::Modify(ModifyKind::Name(RenameMode::Any));
    }
    Some(event)
}

fn should_ignore_path(
    path: &Path,
    ignored_paths: &[RcStr],
    node_modules_regexes: Option<&RegexSet>,
) -> bool {
    if ignored_paths.is_empty() {
        return false;
    }

    let watch_node_module = node_modules_regexes
        .map(|regexes| matches_node_module_package(path, regexes))
        .unwrap_or(false);

    path.components().any(|component| {
        let Component::Normal(name) = component else {
            return false;
        };
        let Some(name) = name.to_str() else {
            return false;
        };

        ignored_paths.iter().any(|ignored| {
            ignored.as_str() == name && (name != "node_modules" || !watch_node_module)
        })
    })
}

fn matches_node_module_package(path: &Path, regexes: &RegexSet) -> bool {
    let mut components = path.components().filter_map(|component| match component {
        Component::Normal(name) => name.to_str(),
        _ => None,
    });
    let mut matches = false;

    while let Some(component) = components.next() {
        if component != "node_modules" {
            continue;
        }
        matches = false;
        let Some(first) = components.next() else {
            continue;
        };
        if first.starts_with('@') {
            if let Some(second) = components.next() {
                matches = regexes.is_match(&format!("{first}/{second}"));
            }
        } else {
            matches = regexes.is_match(first);
        }
    }

    matches
}

#[instrument(
    parent = None,
    level = "info",
    name = "file change",
    skip_all,
    fields(
        paths = %SpanPaths(invalidation_reason_paths),
        invalidators = invalidators.len(),
    )
)]
fn invalidate(
    inner: &impl DiskFileSystemWatcherApi,
    turbo_tasks: &dyn TurboTasksApi,
    report_invalidation_reason: bool,
    invalidation_reason_paths: &[PathBuf],
    invalidators: Vec<Invalidator>,
) {
    if invalidators.is_empty() {
        return;
    }
    if report_invalidation_reason {
        let reasons = invalidation_reason_paths
            .iter()
            .filter_map(|path| format_absolute_fs_path(path, inner.name(), inner.root_path()))
            .map(|path| WatchChange { path });
        Invalidator::invalidate_all_with_reasons(invalidators, turbo_tasks, reasons);
    } else {
        Invalidator::invalidate_all(invalidators, turbo_tasks);
    }
}

/// Invalidation was caused by a watcher rescan event. This will likely invalidate *every* watched
/// file.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct InvalidateRescan {
    path: RcStr,
}

impl InvalidationReason for InvalidateRescan {
    fn kind(&self) -> Option<StaticOrArc<dyn InvalidationReasonKind>> {
        Some(StaticOrArc::Static(&INVALIDATE_RESCAN_KIND))
    }
}

impl fmt::Display for InvalidateRescan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} in filesystem invalidated", self.path)
    }
}

/// [Invalidation kind][InvalidationReasonKind] for [`InvalidateRescan`].
#[derive(PartialEq, Eq, Hash)]
struct InvalidateRescanKind;

static INVALIDATE_RESCAN_KIND: InvalidateRescanKind = InvalidateRescanKind;

impl InvalidationReasonKind for InvalidateRescanKind {
    fn fmt(
        &self,
        reasons: &FxIndexSet<StaticOrArc<dyn InvalidationReason>>,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        let first_reason: &dyn InvalidationReason = &*reasons[0];
        write!(
            f,
            "{} items in filesystem invalidated due to notify::Watcher rescan event ({}, ...)",
            reasons.len(),
            (first_reason as &dyn Any)
                .downcast_ref::<InvalidateRescan>()
                .unwrap()
                .path
        )
    }
}

/// Whether a [`notify::Error`] was caused by a path that no longer exists, e.g. a directory
/// removed between being listed and being read by [`PollWatcher`].
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
fn is_not_found_error(kind: &notify::ErrorKind) -> bool {
    matches!(kind, notify::ErrorKind::Io(err) if err.kind() == std::io::ErrorKind::NotFound)
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        path::{Path, PathBuf},
        time::{Instant, SystemTime},
    };

    use notify::event::{CreateKind, DataChange, RemoveKind};
    use rstest::rstest;
    use turbo_tasks::TurboTasks;
    use turbo_tasks_backend::{BackendOptions, TurboTasksBackend, noop_backing_storage};

    use super::*;
    use crate::watcher::mock_fs_api::MockFileSystem;

    #[test]
    fn span_paths_are_truncated() {
        let paths = |n: usize| {
            (0..n)
                .map(|i| PathBuf::from(format!("p{i}")))
                .collect::<Vec<_>>()
        };
        assert_eq!(SpanPaths(&paths(0)).to_string(), "");
        assert_eq!(SpanPaths(&paths(2)).to_string(), "p0, p1");
        let twenty = (0..20)
            .map(|i| format!("p{i}"))
            .collect::<Vec<_>>()
            .join(", ");
        assert_eq!(SpanPaths(&paths(20)).to_string(), twenty);
        assert_eq!(
            SpanPaths(&paths(21)).to_string(),
            format!("{twenty}, ... (1 more paths)")
        );
        assert_eq!(
            SpanPaths(&paths(25)).to_string(),
            format!("{twenty}, ... (5 more paths)")
        );
    }

    #[cfg(not(miri))]
    #[tokio::test]
    async fn batches_only_tracked_paths() {
        let tt = TurboTasks::new(TurboTasksBackend::new(
            BackendOptions::default(),
            noop_backing_storage(),
        ));
        tt.run_once(async move {
            let invalidator_map = InvalidatorMap::new();
            let dir_invalidator_map = InvalidatorMap::new();
            let metadata_invalidator_map = InvalidatorMap::new();
            let invalidator = turbo_tasks::get_invalidator().unwrap();
            invalidator_map.insert(Arc::new(PathBuf::from("root/file")), invalidator);
            dir_invalidator_map.insert(Arc::new(PathBuf::from("root/listed")), invalidator);
            dir_invalidator_map.insert(Arc::new(PathBuf::from("dirs/sub")), invalidator);

            let content = EventKind::Modify(ModifyKind::Data(DataChange::Any));
            let create = EventKind::Create(CreateKind::Any);
            let remove = EventKind::Remove(RemoveKind::Any);
            let rename = EventKind::Modify(ModifyKind::Name(RenameMode::From));
            for (kind, path, relevant) in [
                (content, "root", false),
                (content, "root/file", true),
                (content, "root/listed", true),
                (create, "root/listed/new", true),
                (create, "root", true),
                (remove, "root", true),
                (rename, "root", true),
                (remove, "dirs", true),
            ] {
                let mut batch =
                    BatchedInvalidations::new(DiskWatcherRecursiveMode::NonRecursive, false);
                let event = notify::Event::new(kind).add_path(PathBuf::from(path));
                assert_eq!(
                    batch.add_event(
                        event,
                        &invalidator_map,
                        &dir_invalidator_map,
                        &metadata_invalidator_map
                    ),
                    relevant,
                    "{kind:?} at {path}",
                );
                assert_eq!(batch.last_updated_path().is_some(), relevant);
            }
            anyhow::Ok(())
        })
        .await
        .unwrap();
    }

    #[cfg(not(miri))]
    #[tokio::test]
    async fn metadata_events_only_invalidate_metadata_readers() {
        let tt = TurboTasks::new(TurboTasksBackend::new(
            BackendOptions::default(),
            noop_backing_storage(),
        ));
        tt.run_once(async move {
            let invalidator_map = InvalidatorMap::new();
            let dir_invalidator_map = InvalidatorMap::new();
            let metadata_invalidator_map = InvalidatorMap::new();
            let path = PathBuf::from("root/file");
            let invalidator = turbo_tasks::get_invalidator().unwrap();
            invalidator_map.insert(Arc::new(path.clone()), invalidator);
            metadata_invalidator_map.insert(Arc::new(path.clone()), invalidator);

            let mut batch =
                BatchedInvalidations::new(DiskWatcherRecursiveMode::NonRecursive, false);
            let event = notify::Event::new(EventKind::Modify(ModifyKind::Metadata(
                MetadataKind::Permissions,
            )))
            .add_path(path.clone());
            assert!(batch.add_event(
                event,
                &invalidator_map,
                &dir_invalidator_map,
                &metadata_invalidator_map
            ));
            batch.execute(
                &invalidator_map,
                &dir_invalidator_map,
                &metadata_invalidator_map,
                |_, _| {},
            );
            assert!(invalidator_map.lock().unwrap().contains_key(path.as_path()));
            assert!(metadata_invalidator_map.lock().unwrap().is_empty());

            metadata_invalidator_map.insert(Arc::new(path.clone()), invalidator);
            let event = notify::Event::new(EventKind::Modify(ModifyKind::Data(DataChange::Any)))
                .add_path(path);
            assert!(batch.add_event(
                event,
                &invalidator_map,
                &dir_invalidator_map,
                &metadata_invalidator_map
            ));
            batch.execute(
                &invalidator_map,
                &dir_invalidator_map,
                &metadata_invalidator_map,
                |_, _| {},
            );
            assert!(invalidator_map.lock().unwrap().is_empty());
            assert!(metadata_invalidator_map.lock().unwrap().is_empty());
            anyhow::Ok(())
        })
        .await
        .unwrap();
    }

    #[cfg(not(miri))]
    #[tokio::test]
    async fn entry_changes_invalidate_directory_and_missing_metadata_reads() {
        let tt = TurboTasks::new(TurboTasksBackend::new(
            BackendOptions::default(),
            noop_backing_storage(),
        ));
        tt.run_once(async move {
            for kind in [
                EventKind::Create(CreateKind::Any),
                EventKind::Remove(RemoveKind::Any),
                EventKind::Modify(ModifyKind::Name(RenameMode::From)),
            ] {
                let invalidator_map = InvalidatorMap::new();
                let dir_invalidator_map = InvalidatorMap::new();
                let metadata_invalidator_map = InvalidatorMap::new();
                let invalidator = turbo_tasks::get_invalidator().unwrap();
                for path in ["root", "root/entry", "root/entry/child"] {
                    metadata_invalidator_map.insert(Arc::new(PathBuf::from(path)), invalidator);
                }
                let mut batch =
                    BatchedInvalidations::new(DiskWatcherRecursiveMode::NonRecursive, false);
                let event = notify::Event::new(kind).add_path(PathBuf::from("root/entry"));
                assert!(batch.add_event(
                    event,
                    &invalidator_map,
                    &dir_invalidator_map,
                    &metadata_invalidator_map
                ));
                batch.execute(
                    &invalidator_map,
                    &dir_invalidator_map,
                    &metadata_invalidator_map,
                    |_, _| {},
                );
                assert!(metadata_invalidator_map.lock().unwrap().is_empty());
            }
            anyhow::Ok(())
        })
        .await
        .unwrap();
    }

    #[cfg(not(miri))]
    #[tokio::test]
    async fn batched_parent_paths_do_not_make_untracked_siblings_relevant() {
        let tt = TurboTasks::new(TurboTasksBackend::new(
            BackendOptions::default(),
            noop_backing_storage(),
        ));
        tt.run_once(async move {
            let invalidator = turbo_tasks::get_invalidator().unwrap();
            let tracked = PathBuf::from("root/file");
            let sibling = PathBuf::from("root/sibling");
            let parent = PathBuf::from("root");
            let create = EventKind::Create(CreateKind::Any);
            for recursive_mode in [
                DiskWatcherRecursiveMode::Recursive,
                DiskWatcherRecursiveMode::NonRecursive,
            ] {
                for kind in [
                    create,
                    EventKind::Remove(RemoveKind::Any),
                    EventKind::Modify(ModifyKind::Name(RenameMode::Any)),
                    EventKind::Any,
                ] {
                    let invalidator_map = InvalidatorMap::new();
                    let dir_invalidator_map = InvalidatorMap::new();
                    let metadata_invalidator_map = InvalidatorMap::new();
                    invalidator_map.insert(Arc::new(tracked.clone()), invalidator);
                    let mut batch = BatchedInvalidations::new(recursive_mode, false);
                    assert!(batch.add_event(
                        Event::new(create).add_path(tracked.clone()),
                        &invalidator_map,
                        &dir_invalidator_map,
                        &metadata_invalidator_map,
                    ));
                    assert_eq!(
                        batch.paths[&*parent],
                        InvalidationFlags::PATH_DIR | InvalidationFlags::PATH_METADATA
                    );
                    assert!(!batch.add_event(
                        Event::new(kind).add_path(sibling.clone()),
                        &invalidator_map,
                        &dir_invalidator_map,
                        &metadata_invalidator_map,
                    ));
                    assert!(!batch.paths.contains_key(&*sibling));
                    assert_eq!(batch.last_updated_path(), Some(tracked.as_path()));
                    if kind == create && recursive_mode == DiskWatcherRecursiveMode::NonRecursive {
                        assert!(batch.new_paths.as_ref().unwrap().contains(&*sibling));
                    }

                    dir_invalidator_map.insert(Arc::new(parent.clone()), invalidator);
                    assert!(batch.add_event(
                        Event::new(kind).add_path(sibling.clone()),
                        &invalidator_map,
                        &dir_invalidator_map,
                        &metadata_invalidator_map,
                    ));
                }
            }
            anyhow::Ok(())
        })
        .await
        .unwrap();
    }

    /// Polls [`tracked_read`] until it has executed more than `previous_runs` times, i.e. until the
    /// watcher has invalidated it.
    async fn wait_for_rerun(fs: &Arc<MockFileSystem>, path: &Path, previous_runs: u64) {
        const WATCH_TIMEOUT: Duration = Duration::from_secs(5);
        let deadline = Instant::now() + WATCH_TIMEOUT;
        loop {
            if fs.tracked_read_strongly_consistent(path).await > previous_runs {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "the watcher did not invalidate {path:?} within {WATCH_TIMEOUT:?}",
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Backdates `path`'s mtime so that a [`PollWatcher`] can see the write that follows it to
    /// avoid mtime truncation issues.
    fn backdate(path: &Path) {
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(10))
            .unwrap();
    }

    /// `recursive_mode` is set explicitly rather than left to the platform default so that both
    /// watching strategies are covered on every host. `TURBO_TASKS_FORCE_WATCH_MODE` still
    /// overrides it, collapsing these into two cases.
    // Miri cannot run the native cases because inotify is unsupported, while the polling cases
    // require Turbo Tasks' link-section registry, which is unavailable under Miri.
    #[cfg(not(miri))]
    #[rstest]
    #[case::native_recursive(None, DiskWatcherRecursiveMode::Recursive)]
    #[case::native_non_recursive(None, DiskWatcherRecursiveMode::NonRecursive)]
    #[case::polling_recursive(Some(Duration::from_millis(20)), DiskWatcherRecursiveMode::Recursive)]
    #[case::polling_non_recursive(
        Some(Duration::from_millis(20)),
        DiskWatcherRecursiveMode::NonRecursive
    )]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn watches_file_and_directory_changes(
        #[case] poll_interval: Option<Duration>,
        #[case] recursive_mode: DiskWatcherRecursiveMode,
    ) {
        let tt = TurboTasks::new(TurboTasksBackend::new(
            BackendOptions::default(),
            noop_backing_storage(),
        ));
        tt.run_once(async move {
            let fs = MockFileSystem::new(DiskWatcherConfig {
                recursive_mode: Some(recursive_mode),
                poll_interval,
                report_invalidation_reason: true,
                ..Default::default()
            });
            let sub_dir = fs.root_path.join("sub");
            let file_path = sub_dir.join("file.txt");
            fs::create_dir(&sub_dir).unwrap();
            fs::write(&file_path, "initial").unwrap();
            backdate(&file_path);

            DiskWatcher::start_watching(fs.clone()).await?;

            // the initial reads register the invalidators that the watcher will later fire
            assert_eq!(fs.tracked_read_strongly_consistent(&file_path).await, 1);
            assert_eq!(fs.tracked_read_strongly_consistent(&sub_dir).await, 1);

            // reading again without touching the filesystem must not re-run anything
            assert_eq!(fs.tracked_read_strongly_consistent(&file_path).await, 1);
            assert_eq!(fs.tracked_read_strongly_consistent(&sub_dir).await, 1);

            // modifying a file invalidates the task that read that file
            fs::write(&file_path, "updated")?;
            wait_for_rerun(&fs, &file_path, 1).await;

            // creating a file invalidates the task that listed the containing directory
            let dir_runs = fs.tracked_read_strongly_consistent(&sub_dir).await;
            fs::write(sub_dir.join("new.txt"), "new")?;
            wait_for_rerun(&fs, &sub_dir, dir_runs).await;

            fs.watcher.stop_watching().await;
            anyhow::Ok(())
        })
        .await
        .unwrap();
    }

    /// Events for paths that nobody has read must not extend the batch: a stream of writes to an
    /// untracked file should not delay the invalidation of a tracked one.
    #[cfg(not(miri))]
    #[rstest]
    #[case::native_recursive(None, DiskWatcherRecursiveMode::Recursive)]
    #[case::native_non_recursive(None, DiskWatcherRecursiveMode::NonRecursive)]
    #[case::polling_recursive(Some(Duration::from_millis(20)), DiskWatcherRecursiveMode::Recursive)]
    #[case::polling_non_recursive(
        Some(Duration::from_millis(20)),
        DiskWatcherRecursiveMode::NonRecursive
    )]
    #[cfg_attr(feature = "ci", ignore = "timing-sensitive, flaky in CI")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn irrelevant_events_do_not_delay_invalidation(
        #[case] poll_interval: Option<Duration>,
        #[case] recursive_mode: DiskWatcherRecursiveMode,
    ) {
        const BATCH_DELAY: Duration = Duration::from_millis(300);
        const CHURN: Duration = Duration::from_secs(3);
        const CHURN_INTERVAL: Duration = Duration::from_millis(50);

        let tt = TurboTasks::new(TurboTasksBackend::new(
            BackendOptions::default(),
            noop_backing_storage(),
        ));
        tt.run_once(async move {
            let fs = MockFileSystem::new(DiskWatcherConfig {
                recursive_mode: Some(recursive_mode),
                poll_interval,
                batch_delay: BATCH_DELAY,
                extended_batch_delay_duration: BATCH_DELAY,
                ..Default::default()
            });
            let sub_dir = fs.root_path.join("sub");
            let file_path = sub_dir.join("file.txt");
            let other_path = sub_dir.join("other.txt");
            fs::create_dir(&sub_dir).unwrap();
            fs::write(&file_path, "initial").unwrap();
            fs::write(&other_path, "0").unwrap();
            backdate(&file_path);
            backdate(&other_path);

            DiskWatcher::start_watching(fs.clone()).await?;
            assert_eq!(fs.tracked_read_strongly_consistent(&file_path).await, 1);

            let churn_start = Instant::now();
            let churn = std::thread::spawn({
                let other_path = other_path.clone();
                move || {
                    let mut i = 0u64;
                    while churn_start.elapsed() < CHURN {
                        i += 1;
                        fs::write(&other_path, i.to_string()).unwrap();
                        std::thread::sleep(CHURN_INTERVAL);
                    }
                }
            });

            std::thread::sleep(CHURN_INTERVAL * 2);
            fs::write(&file_path, "updated")?;
            wait_for_rerun(&fs, &file_path, 1).await;
            let elapsed = churn_start.elapsed();
            assert!(
                elapsed < CHURN - Duration::from_millis(500),
                "invalidation was delayed by unrelated events: took {elapsed:?}"
            );

            churn.join().unwrap();
            fs.watcher.stop_watching().await;
            anyhow::Ok(())
        })
        .await
        .unwrap();
    }

    /// Repeated writes to a tracked file must keep the batch open even though the file's
    /// invalidator was already extracted into the batch by the first write.
    #[cfg(not(miri))]
    #[rstest]
    #[case::native_recursive(None, DiskWatcherRecursiveMode::Recursive)]
    #[case::native_non_recursive(None, DiskWatcherRecursiveMode::NonRecursive)]
    #[case::polling_recursive(Some(Duration::from_millis(20)), DiskWatcherRecursiveMode::Recursive)]
    #[case::polling_non_recursive(
        Some(Duration::from_millis(20)),
        DiskWatcherRecursiveMode::NonRecursive
    )]
    #[cfg_attr(feature = "ci", ignore = "timing-sensitive, flaky in CI")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn repeated_writes_to_tracked_file_are_debounced(
        #[case] poll_interval: Option<Duration>,
        #[case] recursive_mode: DiskWatcherRecursiveMode,
    ) {
        const BATCH_DELAY: Duration = Duration::from_millis(300);
        const CHURN: Duration = Duration::from_millis(1500);
        const CHURN_INTERVAL: Duration = Duration::from_millis(50);

        let tt = TurboTasks::new(TurboTasksBackend::new(
            BackendOptions::default(),
            noop_backing_storage(),
        ));
        tt.run_once(async move {
            let fs = MockFileSystem::new(DiskWatcherConfig {
                recursive_mode: Some(recursive_mode),
                poll_interval,
                batch_delay: BATCH_DELAY,
                extended_batch_delay_duration: BATCH_DELAY,
                ..Default::default()
            });
            let sub_dir = fs.root_path.join("sub");
            let file_path = sub_dir.join("file.txt");
            fs::create_dir(&sub_dir).unwrap();
            fs::write(&file_path, "initial").unwrap();
            backdate(&file_path);

            DiskWatcher::start_watching(fs.clone()).await?;
            assert_eq!(fs.tracked_read_strongly_consistent(&file_path).await, 1);

            let churn_start = Instant::now();
            let churn = std::thread::spawn({
                let file_path = file_path.clone();
                move || {
                    let mut i = 0u64;
                    while churn_start.elapsed() < CHURN {
                        i += 1;
                        fs::write(&file_path, i.to_string()).unwrap();
                        std::thread::sleep(CHURN_INTERVAL);
                    }
                }
            });

            // well past `BATCH_DELAY`, but while the writes are still going on
            tokio::time::sleep(Duration::from_secs(1)).await;
            assert!(churn_start.elapsed() < CHURN);
            assert_eq!(
                fs.tracked_read_strongly_consistent(&file_path).await,
                1,
                "the batch was flushed while the tracked file was still being written"
            );

            churn.join().unwrap();
            wait_for_rerun(&fs, &file_path, 1).await;
            assert_eq!(fs.tracked_read_strongly_consistent(&file_path).await, 2);

            fs.watcher.stop_watching().await;
            anyhow::Ok(())
        })
        .await
        .unwrap();
    }

    /// In non-recursive mode, deleting a watched directory drops its OS watches, but the path
    /// stays in `NonRecursiveWatchingState::watched`. The watch is only re-established by
    /// `restore_all_if_watched` when the directory's creation is processed. Re-reading a file in it
    /// takes `ensure_watched`'s fast path and doesn't watch it again.
    ///
    /// So the creation must restore the watch even when nothing currently depends on the
    /// directory. That is the case here: the deletion's batch consumed the only invalidator, and
    /// the invalidated read is held back (via `MockFileSystem::read_gate`) until after the
    /// directory has been recreated in a later batch.
    ///
    /// The directory is either recreated in place, or built elsewhere and renamed into place. Runs
    /// in both watching modes, though only non-recursive mode needs watches to be restored.
    #[cfg(not(miri))]
    #[rstest]
    #[case::non_recursive_create(DiskWatcherRecursiveMode::NonRecursive, false)]
    #[case::non_recursive_rename(DiskWatcherRecursiveMode::NonRecursive, true)]
    #[case::recursive_create(DiskWatcherRecursiveMode::Recursive, false)]
    #[case::recursive_rename(DiskWatcherRecursiveMode::Recursive, true)]
    #[cfg_attr(feature = "ci", ignore = "timing-sensitive, flaky in CI")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn recreated_directory_is_watched_again(
        #[case] recursive_mode: DiskWatcherRecursiveMode,
        #[case] rename_into_place: bool,
    ) {
        const BATCH_DELAY: Duration = Duration::from_millis(50);
        // well past `BATCH_DELAY`, so that the removal and the recreation are flushed as separate
        // batches
        const SETTLE: Duration = Duration::from_millis(500);

        let tt = TurboTasks::new(TurboTasksBackend::new(
            BackendOptions::default(),
            noop_backing_storage(),
        ));
        tt.run_once(async move {
            let fs = MockFileSystem::new(DiskWatcherConfig {
                recursive_mode: Some(recursive_mode),
                batch_delay: BATCH_DELAY,
                extended_batch_delay_duration: BATCH_DELAY,
                ..Default::default()
            });
            let dir_a = fs.root_path.join("a");
            let dir_b = dir_a.join("b");
            let file_path = dir_b.join("c.txt");
            fs::create_dir_all(&dir_b)?;
            fs::write(&file_path, "initial")?;
            backdate(&file_path);

            DiskWatcher::start_watching(fs.clone()).await?;
            // watches `a` and `a/b`. Nothing reads or lists the root or `a`.
            assert_eq!(fs.tracked_read_strongly_consistent(&file_path).await, 1);

            // The removal invalidates the read and consumes its invalidator. Hold back the
            // re-execution, so no invalidator is registered under `a` while it is recreated.
            let gate = fs.read_gate.write().await;
            fs::remove_dir_all(&dir_a)?;
            tokio::time::sleep(SETTLE).await;

            if rename_into_place {
                let staging = fs.root_path.join("staging");
                fs::create_dir_all(staging.join("b"))?;
                fs::write(staging.join("b").join("c.txt"), "recreated")?;
                fs::rename(&staging, &dir_a)?;
            } else {
                fs::create_dir_all(&dir_b)?;
                fs::write(&file_path, "recreated")?;
            }
            tokio::time::sleep(SETTLE).await;

            // re-runs because of the removal, and registers the read again
            drop(gate);
            assert_eq!(fs.tracked_read_strongly_consistent(&file_path).await, 2);

            fs::write(&file_path, "modified")?;
            wait_for_rerun(&fs, &file_path, 2).await;

            fs.watcher.stop_watching().await;
            anyhow::Ok(())
        })
        .await
        .unwrap();
    }

    /// A read that re-registers after a directory was recreated, but before its watch was restored,
    /// takes `ensure_watched`'s fast path without a live watch. Changes in that window produce no
    /// events, so the reader must be invalidated once the watch is restored.
    ///
    /// The window is kept open deterministically: writes to an unrelated tracked file keep a batch
    /// pending, which defers restoring the recreated directory's watch until that batch flushes.
    #[cfg(not(miri))]
    #[rstest]
    #[case::non_recursive(DiskWatcherRecursiveMode::NonRecursive)]
    #[case::recursive(DiskWatcherRecursiveMode::Recursive)]
    #[cfg_attr(feature = "ci", ignore = "timing-sensitive, flaky in CI")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn read_registered_before_watch_is_restored_is_invalidated(
        #[case] recursive_mode: DiskWatcherRecursiveMode,
    ) {
        const BATCH_DELAY: Duration = Duration::from_millis(300);
        const SETTLE: Duration = Duration::from_millis(800);
        const CHURN_INTERVAL: Duration = Duration::from_millis(50);
        // fallback, in case the test fails before stopping the writes explicitly
        const MAX_CHURN: Duration = Duration::from_secs(10);

        let tt = TurboTasks::new(TurboTasksBackend::new(
            BackendOptions::default(),
            noop_backing_storage(),
        ));
        tt.run_once(async move {
            let fs = MockFileSystem::new(DiskWatcherConfig {
                recursive_mode: Some(recursive_mode),
                batch_delay: BATCH_DELAY,
                extended_batch_delay_duration: BATCH_DELAY,
                ..Default::default()
            });
            let dir_a = fs.root_path.join("a");
            let dir_b = dir_a.join("b");
            let file_path = dir_b.join("c.txt");
            let other_dir = fs.root_path.join("other");
            let other_path = other_dir.join("x.txt");
            fs::create_dir_all(&dir_b)?;
            fs::create_dir_all(&other_dir)?;
            fs::write(&file_path, "initial")?;
            fs::write(&other_path, "0")?;
            backdate(&file_path);
            backdate(&other_path);

            DiskWatcher::start_watching(fs.clone()).await?;
            assert_eq!(fs.tracked_read_strongly_consistent(&file_path).await, 1);
            assert_eq!(fs.tracked_read_strongly_consistent(&other_path).await, 1);

            // The removal invalidates the read and consumes its invalidator. Hold back the
            // re-execution until the directory has been recreated.
            let gate = fs.read_gate.write().await;
            fs::remove_dir_all(&dir_a)?;
            tokio::time::sleep(SETTLE).await;

            // Keep a batch pending with writes to an unrelated tracked file, so that restoring the
            // recreated directory's watch is deferred until that batch flushes.
            let churn_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let churn = std::thread::spawn({
                let other_path = other_path.clone();
                let churn_done = churn_done.clone();
                move || {
                    let churn_start = Instant::now();
                    let mut i = 0u64;
                    while !churn_done.load(std::sync::atomic::Ordering::Relaxed)
                        && churn_start.elapsed() < MAX_CHURN
                    {
                        i += 1;
                        fs::write(&other_path, i.to_string()).unwrap();
                        std::thread::sleep(CHURN_INTERVAL);
                    }
                }
            });
            std::thread::sleep(CHURN_INTERVAL * 2);

            fs::create_dir_all(&dir_b)?;
            fs::write(&file_path, "recreated")?;
            std::thread::sleep(CHURN_INTERVAL * 2);

            // Re-register the read while the batch (and the watch restoration) is still pending.
            drop(gate);
            assert_eq!(fs.tracked_read_strongly_consistent(&file_path).await, 2);

            // In non-recursive mode, there is no watch on `a/b` yet, so this produces no event.
            fs::write(&file_path, "modified")?;

            churn_done.store(true, std::sync::atomic::Ordering::Relaxed);
            churn.join().unwrap();
            wait_for_rerun(&fs, &file_path, 2).await;

            fs.watcher.stop_watching().await;
            anyhow::Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn filters_rename_events_without_breaking_both_invariant() {
        let tt = TurboTasks::new(TurboTasksBackend::new(
            BackendOptions::default(),
            noop_backing_storage(),
        ));
        tt.run_once(async {
            let watcher = DiskWatcher::new_with_ignored_paths(
                DiskWatcherConfig::default(),
                vec!["node_modules".into()],
            );
            let visible_path = PathBuf::from("project/src/old.js");
            let ignored_path = PathBuf::from("project/node_modules/pkg/new.js");
            let invalidator_map = InvalidatorMap::new();
            let dir_invalidator_map = InvalidatorMap::new();
            let metadata_invalidator_map = InvalidatorMap::new();
            invalidator_map.insert(
                Arc::new(visible_path.clone()),
                turbo_tasks::get_invalidator().unwrap(),
            );

            let event = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Both)))
                .add_path(visible_path.clone())
                .add_path(ignored_path.clone());
            let event = filter_event_paths(event, |path| watcher.should_ignore_path(path)).unwrap();

            assert_eq!(event.paths.as_slice(), std::slice::from_ref(&visible_path));
            assert!(matches!(
                event.kind,
                EventKind::Modify(ModifyKind::Name(RenameMode::Any))
            ));

            let mut batch = BatchedInvalidations::new(DiskWatcherRecursiveMode::Recursive, false);
            assert!(batch.add_event(
                event,
                &invalidator_map,
                &dir_invalidator_map,
                &metadata_invalidator_map
            ));
            let flags = batch.paths.get(visible_path.as_path()).unwrap();
            assert!(flags.contains(InvalidationFlags::PATH_AND_CHILDREN));
            assert!(flags.contains(InvalidationFlags::PATH_AND_CHILDREN_DIR));

            let event = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Both)))
                .add_path(PathBuf::from("project/src/old.js"))
                .add_path(PathBuf::from("project/src/new.js"));
            let event = filter_event_paths(event, |path| watcher.should_ignore_path(path)).unwrap();
            assert!(matches!(
                event.kind,
                EventKind::Modify(ModifyKind::Name(RenameMode::Both))
            ));

            let event = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Both)))
                .add_path(ignored_path.clone())
                .add_path(ignored_path.join("nested"));
            assert!(filter_event_paths(event, |path| watcher.should_ignore_path(path)).is_none());
            anyhow::Ok(())
        })
        .await
        .unwrap();
    }

    #[test]
    fn watches_matching_node_modules_packages() {
        let watcher = DiskWatcher::new_with_ignored_paths(
            DiskWatcherConfig::default(),
            vec![
                "node_modules".into(),
                "!node_modules/rc-.*".into(),
                "!node_modules/.*cssinjs.*".into(),
                "!node_modules/@rc-component/.*".into(),
            ],
        );

        for path in [
            "project/node_modules/rc-util/index.js",
            "project/node_modules/@ant-design/cssinjs/index.js",
            "project/node_modules/@rc-component/trigger/index.js",
            "project/node_modules/.pnpm/rc-util@5.0.0/node_modules/rc-util/index.js",
        ] {
            assert!(!watcher.should_ignore_path(Path::new(path)));
        }
    }

    #[test]
    fn ignores_non_matching_node_modules_packages() {
        let watcher = DiskWatcher::new_with_ignored_paths(
            DiskWatcherConfig::default(),
            vec!["node_modules".into(), "!node_modules/rc-.*".into()],
        );

        assert!(watcher.should_ignore_path(Path::new("project/node_modules/react/index.js")));
        assert!(watcher.should_ignore_path(Path::new(
            "project/node_modules/rc-util/node_modules/react/index.js",
        )));
        assert!(watcher.should_ignore_path(Path::new(
            "project/node_modules/rc-util/node_modules/@scope",
        )));
        assert!(!watcher.should_ignore_path(Path::new("project/src/index.js")));
    }

    #[test]
    fn filters_events_relative_to_watched_root() {
        let root = Path::new("/global/lib/node_modules");
        let ignored_paths = vec![
            "node_modules".into(),
            "generated".into(),
            "!node_modules/@scope/watched".into(),
        ];
        let watcher = DiskWatcher::new_with_ignored_paths(
            DiskWatcherConfig {
                ignore_paths_relative_to_root: true,
                ..Default::default()
            },
            ignored_paths.clone(),
        );

        let source = root.join("linked/index.js");
        let watched_dependency = root.join("linked/node_modules/@scope/watched/index.js");
        let event = Event::new(EventKind::Any)
            .add_path(source.clone())
            .add_path(root.join("linked/generated/index.js"))
            .add_path(root.join("linked/node_modules/ignored/index.js"))
            .add_path(watched_dependency.clone());
        let event = watcher.filter_event(event, root).unwrap();
        assert_eq!(event.paths, [source.clone(), watched_dependency]);

        let default_watcher =
            DiskWatcher::new_with_ignored_paths(DiskWatcherConfig::default(), ignored_paths);
        let event = Event::new(EventKind::Any).add_path(source);
        assert!(default_watcher.filter_event(event, root).is_none());
    }

    #[test]
    fn ignores_invalid_node_modules_regexes() {
        let watcher = DiskWatcher::new_with_ignored_paths(
            DiskWatcherConfig::default(),
            vec!["node_modules".into(), "!node_modules/[".into()],
        );

        assert!(watcher.should_ignore_path(Path::new("project/node_modules/rc-util/index.js",)));
    }

    #[test]
    fn wasm_watch_guard_deactivates_on_drop_and_isolates_restarts() {
        let (guard1, active1) = WasmWatchGuard::new();
        assert!(active1.load(Ordering::Acquire));

        drop(guard1);
        assert!(!active1.load(Ordering::Acquire));

        // Restarting watching mints a new token without re-enabling the stopped registration.
        let (_guard2, active2) = WasmWatchGuard::new();
        assert!(!active1.load(Ordering::Acquire));
        assert!(active2.load(Ordering::Acquire));
    }
}
