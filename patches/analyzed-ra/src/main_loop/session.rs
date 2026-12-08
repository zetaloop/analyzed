use std::{
    collections::BTreeMap,
    fs,
    panic::AssertUnwindSafe,
    sync::Once,
    time::{Duration, Instant},
};

use crossbeam_channel::Sender;
use ide::FileId;
use lsp_types::Uri;
use triomphe::Arc;
use vfs::{ChangeKind, LineEndings, VfsPath};

use crate::{
    config::ConfigChange, global_state::FetchWorkspaceRequest, shared_analyzer::ChangedPath,
};

impl crate::global_state::GlobalState {
    pub(crate) fn document_changed(&mut self, path: VfsPath) {
        let id = self.shared.vfs_path_to_file_id(&path).ok().flatten();
        self.changed_paths.push(ChangedPath {
            path,
            kind: if id.is_some() {
                ChangeKind::Modify
            } else {
                ChangeKind::Create
            },
            id,
        });
    }

    pub(crate) fn process_shared_changes(&mut self) -> (bool, Option<Duration>) {
        if !self.reload_pending
            && !self.proc_macro_clients_failed
            && !self.shared.reload_registered()
            && !self.shared.rebuild_registered()
        {
            self.proc_macro_clients = self.shared.proc_macro_clients();
        }
        let shared = self.shared.clone();
        let generation_changed = shared.config_generation_changed();
        let mut modified_ratoml_files = BTreeMap::new();
        let mut workspace_structure_change = None;
        let mut changed = !self.changed_paths.is_empty();
        let mut cancellation_time = None;
        let additional_files = self
            .config
            .discover_workspace_config()
            .map(|cfg| {
                cfg.files_to_watch
                    .iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        for ChangedPath { path, kind, id } in std::mem::take(&mut self.changed_paths) {
            if path.name_and_extension() == Some(("minicore", Some("rs"))) {
                self.minicore.minicore_text = self.shared.minicore();
            }
            if path.name_and_extension() == Some(("rust-analyzer", Some("toml"))) {
                let text = self
                    .mem_docs
                    .get(&path)
                    .and_then(|doc| std::str::from_utf8(&doc.data).ok())
                    .map(ToOwned::to_owned)
                    .or_else(|| {
                        shared
                            .ratoml_files()
                            .into_iter()
                            .find(|(p, _, _, _)| *p == path)
                            .map(|(_, _, _, text)| text)
                    })
                    .or_else(|| path.as_path().and_then(|p| fs::read_to_string(p).ok()));
                modified_ratoml_files.insert(path.clone(), text);
            }
            if kind == ChangeKind::Delete
                && let Some(id) = id
            {
                self.diagnostics.clear_native_for(id);
            }
            if let Some(abs) = path.as_path() {
                if kind != ChangeKind::Modify {
                    workspace_structure_change
                        .get_or_insert((abs.to_owned(), false))
                        .1 |= self.crate_graph_file_dependencies.contains(&path);
                } else if crate::reload::should_refresh_for_change(abs, kind, &additional_files) {
                    workspace_structure_change.get_or_insert((abs.to_owned(), false));
                }
            }
        }
        if changed || generation_changed {
            let open_files = self
                .mem_docs
                .iter()
                .filter(|path| {
                    !self.source_root_config.path_is_library(path)
                        && !path
                            .as_path()
                            .is_some_and(|p| self.config.excluded().any(|ex| p.starts_with(&ex)))
                })
                .filter_map(|path| {
                    let doc = self.mem_docs.get(path)?;
                    let text = std::str::from_utf8(&doc.data).ok()?.to_owned();
                    let (text, line_endings) = LineEndings::normalize(text);
                    Some((path.clone(), text, line_endings))
                })
                .collect::<Vec<_>>();

            let sync_start = Instant::now();
            let sync = match shared.sync_open_files(open_files, generation_changed) {
                Ok(sync) => sync,
                Err(error) => {
                    tracing::error!("failed to sync shared analyzer overlay: {error}");
                    return (false, None);
                }
            };
            cancellation_time = Some(sync_start.elapsed());

            if sync.changed {
                changed = true;
            }
            for file_id in sync.removed_files {
                self.diagnostics.clear_native_for(file_id);
            }
        }

        if (generation_changed || !modified_ratoml_files.is_empty()) && !self.workspaces.is_empty()
        {
            self.update_ratoml(modified_ratoml_files);
            changed = true;
        }
        if changed && !matches!(&workspace_structure_change, Some((.., true))) {
            let modified_rust_files = self
                .mem_docs
                .iter()
                .filter(|path| {
                    path.as_path()
                        .is_some_and(|path| path.extension() == Some("rs"))
                })
                .filter_map(|path| shared.vfs_path_to_file_id(path).ok().flatten())
                .collect::<Vec<_>>();
            if !modified_rust_files.is_empty() {
                _ = self.deferred_task_queue.sender.send(
                    crate::main_loop::DeferredTask::CheckProcMacroSources(modified_rust_files),
                );
            }
        }

        if let Some((path, force_crate_graph_reload)) = workspace_structure_change {
            self.enqueue_workspace_fetch(path, force_crate_graph_reload);
        }

        (changed, cancellation_time)
    }

    pub(crate) fn reload_config_from_shared(&mut self) {
        self.update_ratoml(Default::default());
    }

    fn update_ratoml(&mut self, modified: BTreeMap<VfsPath, Option<String>>) {
        let shared = &self.shared;
        let mut change = ConfigChange::default();
        if let Some(path) = Self::user_config_path() {
            let logical = VfsPath::from(path.clone());
            let text = modified
                .get(&logical)
                .cloned()
                .or_else(|| {
                    self.mem_docs.get(&logical).and_then(|doc| {
                        std::str::from_utf8(&doc.data)
                            .ok()
                            .map(|s| Some(s.to_owned()))
                    })
                })
                .or_else(|| fs::read_to_string(path).ok().map(Some));
            if let Some(text) = text {
                change.change_user_config(text.map(Arc::from));
            }
        }
        let workspace_paths = self.workspace_ratoml_paths();
        let mut files = shared
            .ratoml_files()
            .into_iter()
            .map(|(path, id, library, text)| (path, (id, library, Some(text))))
            .collect::<BTreeMap<_, _>>();
        for (path, text) in self
            .mem_docs
            .iter()
            .filter(|p| p.name_and_extension() == Some(("rust-analyzer", Some("toml"))))
            .filter_map(|p| {
                Some((
                    p.clone(),
                    Some(
                        std::str::from_utf8(&self.mem_docs.get(p)?.data)
                            .ok()?
                            .to_owned(),
                    ),
                ))
            })
            .chain(modified)
        {
            if let Some((id, library)) = shared.source_root_for_path(&path) {
                files.insert(path, (id, library, text));
            }
        }
        for (path, (id, library, text)) in files {
            Self::apply_ratoml(
                &mut change,
                &workspace_paths,
                path,
                id,
                library,
                text.map(Arc::from),
            );
        }
        change.change_source_root_parent_map(Arc::new(shared.source_root_parent_map()));
        let (config, errors, should_update) = self.config.apply_change(change);
        self.config_errors = (!errors.is_empty()).then_some(errors);
        if should_update {
            self.update_configuration(config);
        } else {
            self.config = Arc::new(config);
        }
    }

    pub(crate) fn filter_diagnostics(
        &self,
        diagnostics: Vec<lsp_types::Diagnostic>,
    ) -> Vec<lsp_types::Diagnostic> {
        let rustc_diagnostics = diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.source.as_deref() == Some("rustc"))
            .map(diagnostic_key)
            .collect::<Vec<_>>();

        diagnostics
            .into_iter()
            .filter(|diagnostic| {
                diagnostic.source.as_deref() != Some("rust-analyzer")
                    || !rustc_diagnostics
                        .iter()
                        .any(|key| *key == diagnostic_key(diagnostic))
            })
            .collect()
    }

    pub(crate) fn publish_changed_diagnostics(&mut self, file_id: FileId) {
        let Some(uri) = self.shared.file_id_to_url(file_id) else {
            return;
        };
        let version = crate::lsp::from_proto::vfs_path(&uri)
            .ok()
            .and_then(|path| self.mem_docs.get(&path).map(|it| it.version));

        let diagnostics = self
            .diagnostics
            .diagnostics_for(file_id)
            .cloned()
            .collect::<Vec<_>>();
        let diagnostics = self.filter_diagnostics(diagnostics);
        self.publish_diagnostics(uri, version, diagnostics);
    }

    pub(crate) fn mark_prime_caches_gc(&mut self) {
        crate::shared_analyzer::shared_analyzer_registry().request_gc();
    }

    pub(crate) fn handle_event(&mut self, event: super::Event) {
        self.shared.set_busy(true);
        self._handle_event(event);
        let idle = self.is_quiescent()
            && self.task_pool.handle.is_empty()
            && self.fmt_pool.handle.is_empty();
        self.shared.set_busy(!idle);
    }

    pub(crate) fn handle_shared_task(&mut self, task: super::Task) -> Option<Duration> {
        match task {
            super::Task::SharedReloadReady(operation) => {
                self.handle_shared_reload_ready(operation);
                None
            }
            super::Task::SharedRebuildReady(operation) => {
                self.handle_shared_rebuild_ready(operation);
                None
            }
            super::Task::WorkspaceUpdated(runtime) => {
                if self.shared.is_same_session(&runtime) && self.shared.workspace_update_pending() {
                    self.fetch_workspaces_queue.request_op(
                        "shared workspace updated".to_owned(),
                        FetchWorkspaceRequest {
                            path: None,
                            force_crate_graph_reload: false,
                        },
                    );
                }
                None
            }
            super::Task::SharedBuildDataReady(cause, operation) => {
                self.handle_shared_build_data_ready(cause, operation);
                None
            }
            super::Task::SharedProcMacrosReady(cause, operation) => {
                self.handle_shared_proc_macros_ready(cause, operation);
                None
            }
            super::Task::RetryDeferred(task) => {
                self.deferred_task_queue.sender.send(task).unwrap();
                None
            }
            super::Task::RetryDiscoverTests(subscriptions) => {
                self.spawn_discover_tests(subscriptions);
                None
            }
            _ => unreachable!("upstream task handled by the main loop"),
        }
    }

    pub(crate) fn update_diagnostics(&mut self) {
        let generation = self.diagnostics.next_generation();
        let subscriptions: std::sync::Arc<[FileId]> =
            self.workspace_file_ids().into_iter().collect();
        self.spawn_native_diagnostics(generation, subscriptions);
    }

    pub(crate) fn update_tests(&mut self) {
        if !self.vfs_done {
            return;
        }
        let subscriptions = self.workspace_file_ids();
        self.spawn_discover_tests(subscriptions);
    }

    fn workspace_file_ids(&self) -> Vec<FileId> {
        let shared = &self.shared;
        let file_ids = self
            .mem_docs
            .iter()
            .filter_map(|path| shared.vfs_path_to_file_id(path).ok().flatten())
            .collect::<Vec<_>>();
        let mut snapshot = self.snapshot();
        loop {
            let replay = snapshot.replay();
            let result = file_ids
                .iter()
                .copied()
                .filter(|&file_id| {
                    snapshot
                        .analysis
                        .is_library_file(file_id)
                        .is_ok_and(|it| !it)
                })
                .collect();
            if replay.replayable() {
                drop(snapshot);
                if let Some(next) = replay.next() {
                    snapshot = next;
                    continue;
                }
            }
            return result;
        }
    }
}

pub(crate) fn prime_caches(
    pending: &crate::shared_analyzer::SharedAnalyzerPendingAnalysis,
    f: impl FnOnce(ide::Analysis) -> ide::Cancellable<()>,
) -> ide::Cancellable<()> {
    let (analysis, snapshot) = pending.activate_snapshot()?;
    let result = std::panic::catch_unwind(AssertUnwindSafe(|| f(analysis)));
    if snapshot.replay_after_write() {
        return Err(ide_db::base_db::salsa::Cancelled::Local);
    }
    match result {
        Ok(result) => result,
        Err(payload) => std::panic::resume_unwind(payload),
    }
}

pub(crate) fn discover_tests(
    snapshot: crate::shared_global_state::PendingGlobalStateSnapshot,
    subscriptions: Vec<FileId>,
    f: impl FnOnce(crate::global_state::GlobalStateSnapshot) -> super::Task
    + Send
    + std::panic::UnwindSafe
    + 'static,
) -> impl FnOnce(Sender<super::Task>) + Send + std::panic::UnwindSafe + 'static {
    move |sender| {
        let Ok(snapshot) = snapshot.activate() else {
            return;
        };
        let replay = snapshot.replay();
        let result = std::panic::catch_unwind(AssertUnwindSafe(|| f(snapshot)));
        if replay.after_write() {
            _ = sender.send(super::Task::RetryDiscoverTests(subscriptions));
            return;
        }
        match result {
            Ok(task) => {
                _ = sender.send(task);
            }
            Err(payload) => std::panic::resume_unwind(payload),
        }
    }
}

pub(crate) fn check_if_indexed(
    snapshot: crate::shared_global_state::PendingGlobalStateSnapshot,
    uri: Uri,
    f: impl FnOnce(crate::global_state::GlobalStateSnapshot, Sender<super::Task>)
    + Send
    + std::panic::UnwindSafe
    + 'static,
) -> impl FnOnce(Sender<super::Task>) + Send + std::panic::UnwindSafe + 'static {
    move |sender| {
        let Ok(snapshot) = snapshot.activate() else {
            return;
        };
        let replay = snapshot.replay();
        let (pending, tasks) = crossbeam_channel::unbounded();
        let result = std::panic::catch_unwind(AssertUnwindSafe(|| f(snapshot, pending)));
        if replay.after_write() {
            sender
                .send(super::Task::RetryDeferred(
                    super::DeferredTask::CheckIfIndexed(uri),
                ))
                .unwrap();
        } else if let Err(payload) = result {
            std::panic::resume_unwind(payload);
        } else {
            for task in tasks {
                sender.send(task).unwrap();
            }
        }
    }
}

pub(crate) fn check_proc_macro_sources(
    analysis: AssertUnwindSafe<crate::shared_analyzer::SharedAnalyzerPendingAnalysis>,
    modified_rust_files: Vec<FileId>,
    f: impl FnOnce(AssertUnwindSafe<ide::Analysis>, Sender<super::Task>)
    + Send
    + std::panic::UnwindSafe
    + 'static,
) -> impl FnOnce(Sender<super::Task>) + Send + std::panic::UnwindSafe + 'static {
    move |sender| {
        let Ok((analysis, snapshot)) = analysis.0.activate_snapshot() else {
            return;
        };
        let (pending, tasks) = crossbeam_channel::unbounded();
        let result =
            std::panic::catch_unwind(AssertUnwindSafe(|| f(AssertUnwindSafe(analysis), pending)));
        if snapshot.replay_after_write() {
            sender
                .send(super::Task::RetryDeferred(
                    super::DeferredTask::CheckProcMacroSources(modified_rust_files),
                ))
                .unwrap();
        } else if let Err(payload) = result {
            std::panic::resume_unwind(payload);
        } else {
            for task in tasks {
                sender.send(task).unwrap();
            }
        }
    }
}

pub(crate) fn fetch_native_diagnostics(
    pending: &AssertUnwindSafe<&crate::shared_global_state::PendingGlobalStateSnapshot>,
    subscriptions: std::sync::Arc<[FileId]>,
    slice: std::ops::Range<usize>,
    kind: super::NativeDiagnosticsFetchKind,
) -> Vec<(FileId, Vec<lsp_types::Diagnostic>)> {
    let semantic = matches!(kind, super::NativeDiagnosticsFetchKind::Semantic);
    let Ok(mut snapshot) = pending.0.activate() else {
        return Vec::new();
    };
    loop {
        let replay = snapshot.replay();
        let diagnostics = crate::diagnostics::_fetch_native_diagnostics(
            &snapshot,
            subscriptions.clone(),
            slice.clone(),
            if semantic {
                super::NativeDiagnosticsFetchKind::Semantic
            } else {
                super::NativeDiagnosticsFetchKind::Syntax
            },
        );
        if !replay.replayable() {
            return diagnostics;
        }
        drop(snapshot);
        let Some(next) = replay.next() else {
            return diagnostics;
        };
        snapshot = next;
    }
}

fn diagnostic_key(diagnostic: &lsp_types::Diagnostic) -> (lsp_types::Range, Option<String>) {
    let code = diagnostic.code.as_ref().map(|code| match code {
        lsp_types::Code::Int(code) => code.to_string(),
        lsp_types::Code::String(code) => code.clone(),
    });

    (diagnostic.range, code)
}

pub(super) fn initialize_rayon() {
    static RAYON: Once = Once::new();

    RAYON.call_once(|| {
        _ = rayon::ThreadPoolBuilder::new()
            .thread_name(|index| format!("RayonWorker{index}"))
            .stack_size(stdx::thread::DEFAULT_STACK_SIZE)
            .build_global();
    });
}

#[cfg(feature = "dhat")]
pub(super) fn initialize_profiler(path: Option<paths::AbsPathBuf>) {
    if let Some(path) = path {
        crate::DHAT_PROFILER
            .lock()
            .unwrap()
            .get_or_insert_with(|| (super::start_profiler(&path), path));
    }
}
