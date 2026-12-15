use super::*;

fn eq_ignore_underscore(s1: &str, s2: &str) -> bool {
    s1.len() == s2.len()
        && s1.as_bytes().iter().zip(s2.as_bytes()).all(|(c1, c2)| {
            let c1_underscore = c1 == &b'_' || c1 == &b'-';
            let c2_underscore = c2 == &b'_' || c2 == &b'-';
            c1 == c2 || (c1_underscore && c2_underscore)
        })
}

#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct MacroSelection {
    no_attributes: BTreeSet<CrateBuilderId>,
    disabled: BTreeMap<CrateBuilderId, Box<[Box<str>]>>,
}

impl LoadedWorkspace {
    fn inherit_file(
        &mut self,
        id: FileId,
        file: &LoadedWorkspaceFile,
        endings: Option<LineEndings>,
    ) {
        let files = Arc::make_mut(&mut self._vfs);
        files.insert(id, file.key.clone(), file.path.clone(), file.exists);
        files.additional.insert(id);
        if let Some(endings) = endings {
            Arc::make_mut(&mut self.line_endings).insert(id, endings);
        }
    }

    fn macro_settings(&self, settings: &MacroSettings) -> MacroSelection {
        let mut active = MacroSelection::default();
        if settings.expand_proc_attr_macros && settings.ignored_proc_macros.is_empty() {
            return active;
        }
        for (id, result) in &self.input.proc_macros {
            let Ok(macros) = result else { continue };
            if !settings.expand_proc_attr_macros
                && macros
                    .iter()
                    .any(|m| m.kind == load_cargo::ProcMacroKind::Attr)
            {
                active.no_attributes.insert(*id);
            }
            let (name, _) = self.input.proc_macro_source.paths[id]
                .as_ref()
                .expect("loaded macros have a library");
            if let Some((_, ignored)) = settings
                .ignored_proc_macros
                .iter()
                .find(|(krate, _)| eq_ignore_underscore(krate, name))
            {
                let disabled: Box<[_]> = macros
                    .iter()
                    .filter(|m| ignored.iter().any(|v| &**v == m.name.as_str()))
                    .map(|m| m.name.as_str().into())
                    .collect();
                if !disabled.is_empty() {
                    active.disabled.insert(*id, disabled);
                }
            }
        }
        active
    }

    pub(super) fn crates_for(&self, settings: &MacroSettings) -> &FxHashMap<ide::Crate, Revision> {
        if self.crates.len() == 1 {
            return self.crates.first_key_value().unwrap().1;
        }
        &self.crates[&self.macro_settings(settings)]
    }
}

impl SharedWorld {
    pub(super) fn macro_views(
        &self,
        id: &WorkspaceId,
        ws: &LoadedWorkspace,
    ) -> BTreeSet<MacroSelection> {
        let mut views: BTreeSet<_> = self
            .session_overlays
            .values()
            .filter(|o| o.workspaces.contains(id))
            .map(|o| ws.macro_settings(&o.macros))
            .collect();
        if views.is_empty() {
            views.insert(MacroSelection::default());
        }
        views
    }

    pub(super) fn needs_macro_view(&self, ids: &[WorkspaceId], settings: &MacroSettings) -> bool {
        self.loaded_workspaces_in(ids)
            .any(|ws| !ws.crates.contains_key(&ws.macro_settings(settings)))
    }

    pub(super) fn proc_macro_clients(&self) -> Vec<Arc<ProcMacroClient>> {
        self.loaded_workspaces
            .values()
            .filter_map(|ws| ws.input.proc_macro_source.client().cloned())
            .collect()
    }

    pub(super) fn proc_macro_clients_for(
        &self,
        workspace_ids: &[WorkspaceId],
    ) -> Vec<Option<anyhow::Result<ProcMacroClient>>> {
        workspace_ids
            .iter()
            .map(|index| {
                self.loaded_workspaces[index]
                    .input
                    .proc_macro_source
                    .server()
                    .map(|client| client.map_err(anyhow::Error::new))
            })
            .collect()
    }

    pub(super) fn build_data_snapshot(
        &self,
        workspace_ids: &[WorkspaceId],
        workspaces: &[ProjectWorkspace],
        build_scripts: &[anyhow::Result<WorkspaceBuildScripts>],
        rebuild: bool,
    ) -> anyhow::Result<Option<BuildDataSnapshot>> {
        if workspace_ids.len() != workspaces.len() || workspaces.len() != build_scripts.len() {
            anyhow::bail!("shared build-data response is inconsistent");
        }

        let mut updates = Vec::with_capacity(workspaces.len());
        for ((index, workspace), build_scripts) in
            workspace_ids.iter().zip(workspaces).zip(build_scripts)
        {
            let loaded = &self.loaded_workspaces[index];
            if !matches!(
                workspace.kind,
                ProjectWorkspaceKind::DetachedFile { cargo: None, .. }
            ) && !loaded.workspace.eq_ignore_build_data(workspace)
            {
                return Ok(None);
            }
            let mut workspace = workspace.clone();
            workspace.set_build_scripts(build_scripts.as_ref().ok().cloned().unwrap_or_default());
            updates.push(BuildDataWorkspace {
                id: index.clone(),
                workspace,
                load: loaded.load.clone(),
                files: loaded._vfs.clone(),
                source: loaded.input.proc_macro_source.clone(),
                complete: build_scripts
                    .as_ref()
                    .is_ok_and(|scripts| scripts.error().is_none()),
            });
        }
        Ok(Some(BuildDataSnapshot {
            workspaces: updates,
            rejected: rebuild.then(|| self.proc_macro_clients()),
        }))
    }

    pub(super) fn commit_build_data(
        &mut self,
        prepared: Vec<PreparedBuildDataWorkspace>,
    ) -> anyhow::Result<bool> {
        if prepared.iter().any(|p| {
            self.loaded_workspaces
                .get(&p.id)
                .is_none_or(|ws| !Arc::ptr_eq(&ws._vfs, &p.files))
        }) {
            return Ok(false);
        }
        // A watched output can already be loaded by another workspace.
        let inherited = prepared
            .iter()
            .map(|p| {
                self.loaded_workspaces
                    .values()
                    .filter(|ws| !Arc::ptr_eq(&ws._vfs, &p.files))
                    .flat_map(|ws| ws._vfs.additional.iter().map(move |&id| (ws, id)))
                    .filter(|(ws, id)| !p.files.contains_file(*id) && ws._vfs.exists(*id))
                    .filter_map(|(ws, id)| {
                        let file = &ws._vfs.files_by_id[&id];
                        p.scope
                            .covers(&file.path)
                            .then(|| (id, (file.clone(), ws.line_endings.get(&id).copied())))
                    })
                    .collect::<FxHashMap<_, _>>()
            })
            .collect::<Vec<_>>();
        let mut unused = rustc_hash::FxHashSet::default();
        for (prepared, inherited) in prepared.into_iter().zip(inherited) {
            let loaded = &mut self.loaded_workspaces[&prepared.id];
            drop(prepared.files);
            loaded.scope = Arc::new(prepared.scope);
            for id in prepared.removed {
                Arc::make_mut(&mut loaded._vfs).remove(id);
                Arc::make_mut(&mut loaded.line_endings).remove(&id);
                unused.insert(id);
            }
            for (id, (file, endings)) in inherited {
                loaded.inherit_file(id, &file, endings);
            }
            loaded.summary.files = loaded._vfs.files_by_id.len();
            loaded.workspace = prepared.workspace;
            loaded.input.source_root_config = prepared.source_root_config;
            loaded.input.crate_graph = prepared.crate_graph;
            loaded.input.build_data_loaded = true;
            loaded.input.proc_macros = prepared.macros;
            loaded.input.proc_macros_loaded = loaded.load.macro_state()
                == ProcMacroLoadState::Disabled
                || prepared.source.paths.is_empty();
            loaded.summary.proc_macro_server =
                prepared.source.client.as_ref().is_some_and(Result::is_ok);
            loaded.input.proc_macro_source = prepared.source;
        }
        self.release_files(unused)?;
        Ok(true)
    }

    pub(super) fn release_files(
        &mut self,
        unused: rustc_hash::FxHashSet<FileId>,
    ) -> anyhow::Result<()> {
        let texts = unused
            .into_iter()
            .filter(|&id| !self.loaded_workspaces.values().any(|ws| ws._vfs.exists(id)))
            .map(|id| (id, None))
            .collect();
        self.apply_base_inputs(texts, Default::default())
    }

    pub(super) fn build_data_pending(&self, workspace_ids: &[WorkspaceId]) -> bool {
        workspace_ids.iter().any(|index| {
            self.loaded_workspaces
                .get(index)
                .is_some_and(|workspace| !workspace.input.build_data_loaded)
        })
    }

    pub(super) fn proc_macro_load_request(
        &self,
        ids: &[WorkspaceId],
        refresh: bool,
    ) -> Option<SharedProcMacroLoadRequest> {
        let mut workspaces = Vec::new();
        for id in ids {
            let Some(ws) = self.loaded_workspaces.get(id) else {
                continue;
            };
            if ws.input.build_data_loaded && !ws.input.proc_macros_loaded {
                let original = ws.input.proc_macro_source.clone();
                workspaces.push(MacroTarget {
                    id: id.clone(),
                    source: original.clone(),
                    original,
                });
            }
        }
        if refresh {
            // Peers keep their current workers until their replacement macros are ready.
            for (id, ws) in &self.loaded_workspaces {
                if ids.contains(id) || !ws.input.build_data_loaded || !ws.input.proc_macros_loaded {
                    continue;
                }
                let original = &ws.input.proc_macro_source;
                let Some(key) = original.key() else { continue };
                let Some(client) = self
                    .loaded_workspaces_in(ids)
                    .map(|owner| &owner.input.proc_macro_source)
                    .find(|source| source.key() == Some(key))
                    .and_then(|source| source.client())
                else {
                    continue;
                };
                if original
                    .client()
                    .is_some_and(|old| Arc::ptr_eq(old, client))
                {
                    continue;
                }
                let source = Arc::new(ProcMacroSource {
                    client: Some(Ok(client.clone())),
                    ..(**original).clone()
                });
                workspaces.push(MacroTarget {
                    id: id.clone(),
                    original: original.clone(),
                    source,
                });
            }
        }
        (!workspaces.is_empty()).then_some(SharedProcMacroLoadRequest { workspaces })
    }

    pub(super) fn commit_proc_macro_load(
        &mut self,
        response: SharedProcMacroLoadResponse,
    ) -> anyhow::Result<bool> {
        if response.workspaces.iter().any(|(target, _)| {
            self.loaded_workspaces
                .get(&target.id)
                .is_some_and(|ws| !Arc::ptr_eq(&ws.input.proc_macro_source, &target.original))
        }) {
            return Ok(false);
        }
        for (target, proc_macros) in response.workspaces {
            let Some(workspace) = self.loaded_workspaces.get_mut(&target.id) else {
                continue;
            };
            workspace.input.proc_macro_source = target.source;
            workspace.summary.proc_macro_server =
                workspace.input.proc_macro_source.client().is_some();
            workspace.input.proc_macros = proc_macros;
            workspace.input.proc_macros_loaded = true;
        }

        self.apply_base_inputs(Vec::new(), Default::default())?;
        Ok(true)
    }

    fn inputs_changed(
        &mut self,
        affected: impl Fn(&Self, &WorkspaceUpdate, &MacroSettings) -> bool,
    ) {
        ide_db::gc::changed();
        for overlay in self.session_overlays.values_mut() {
            overlay.view.take();
        }
        for (id, view) in &self.workspace_updates {
            if affected(self, view, &self.session_overlays[id].macros) {
                view.generation.fetch_add(1, Ordering::SeqCst);
                _ = view.sender.try_send(());
            }
        }
    }

    pub(super) fn access(&self) -> Arc<SharedWorldAccess> {
        Arc::clone(&self.access)
    }

    pub(super) fn base_file_access(&self) -> Arc<Mutex<()>> {
        Arc::clone(&self.base_file_access)
    }

    pub(super) fn load_workspace(
        source: SharedAnalyzerWorkspaceLoadSource,
        config: &SharedAnalyzerConfig,
        progress: &(dyn Fn(String) + Sync),
    ) -> anyhow::Result<ProjectWorkspace> {
        match source {
            SharedAnalyzerWorkspaceLoadSource::Project(project) => match project {
                crate::config::LinkedProject::ProjectManifest(manifest) => {
                    ProjectWorkspace::load(manifest, &config.load.cargo, progress)
                }
                crate::config::LinkedProject::InlineProjectJson(project) => Ok(
                    ProjectWorkspace::load_inline(project, &config.load.cargo, progress),
                ),
            },
            SharedAnalyzerWorkspaceLoadSource::DetachedFile(file) => {
                ProjectWorkspace::load_detached_file(&file, &config.load.cargo)
            }
        }
    }

    pub(super) fn prepare_loaded_workspace(
        id: WorkspaceId,
        workspace: ProjectWorkspace,
        config: &SharedAnalyzerConfig,
        rejected_proc_macro_clients: &[Arc<ProcMacroClient>],
        proc_macro_state: ProcMacroLoadState,
        base_file_ids: &SharedBaseFileIds,
    ) -> anyhow::Result<PreparedWorkspaceLoad> {
        let manifest_path = workspace
            .manifest()
            .map(ToString::to_string)
            .unwrap_or_else(|| workspace.workspace_root().to_string());
        let summary_root = workspace.workspace_root().to_string();
        let packages = workspace.n_packages();
        let load_config = config.load.to_load_cargo_config();
        let mut source = ProcMacroSource {
            key: proc_macro_spawn_key(&workspace, &config.load.cargo, &load_config),
            client: None,
            paths: ProcMacroPaths::default(),
        };
        source.bind(config.load.processes, rejected_proc_macro_clients);
        let session_workspace = workspace.clone();
        let loaded = load_workspace_change(
            workspace,
            &config.load.cargo.extra_env,
            &load_config,
            source.server(),
            proc_macro_state,
            |_, path| base_file_ids.resolve(path_key(path)),
        )?;
        let files = loaded.vfs.iter().count();
        let line_endings = loaded
            .file_id_map
            .iter()
            .filter_map(|(&local, &shared)| {
                loaded
                    .vfs
                    .line_endings(local)
                    .map(|endings| (shared, endings))
            })
            .collect();
        let proc_macro_server = loaded.proc_macro_server.as_ref().is_some_and(Result::is_ok);
        let proc_macros_loaded = proc_macro_state != ProcMacroLoadState::NotYetBuilt
            || loaded.proc_macro_paths.is_empty();

        source.paths = loaded.proc_macro_paths;
        Ok(PreparedWorkspaceLoad {
            id,
            texts: loaded.file_texts.into_iter().collect(),
            workspace: LoadedWorkspace {
                scope: Arc::new(scan::ScanScope::new(loaded.entries, loaded.graph_roots)),
                load: config.load.clone(),
                summary: WorkspaceSummary {
                    root: summary_root,
                    manifest: manifest_path,
                    packages,
                    files,
                    proc_macro_server,
                },
                root_path: path_key(&VfsPath::from(
                    session_workspace.workspace_root().to_path_buf(),
                )),
                workspace: session_workspace,
                input: LoadedWorkspaceInput {
                    source_root_config: loaded.source_root_config,
                    crate_graph: loaded.crate_graph,
                    proc_macro_source: Arc::new(source),
                    proc_macros: loaded.proc_macros,
                    proc_macros_loaded,
                    build_data_loaded: !config.load.key.load_out_dirs_from_check,
                },
                _vfs: Arc::new(LoadedWorkspaceFiles::from_vfs(
                    &loaded.vfs,
                    &loaded.file_id_map,
                )),
                line_endings: Arc::new(line_endings),
                build_inputs: Arc::new(()),
                immutable: loaded.immutable,
                crates: Default::default(),
                source_root_parent_map: Default::default(),
            },
        })
    }

    pub(super) fn commit_workspace_batch(
        &mut self,
        loaded: Vec<PreparedWorkspaceLoad>,
    ) -> anyhow::Result<()> {
        let mut changed_files = rustc_hash::FxHashSet::default();
        let mut file_texts = Vec::new();
        for loaded in loaded {
            let index = &loaded.id;
            if self.loaded_workspaces.contains_key(index) {
                let old = &mut self.loaded_workspaces[index];
                let mut workspace = loaded.workspace;
                for (&id, file) in &old._vfs.files_by_id {
                    if !workspace._vfs.contains_file(id) {
                        workspace.inherit_file(id, file, old.line_endings.get(&id).copied());
                    }
                }
                workspace.summary.files = workspace._vfs.files_by_id.len();
                if old.line_endings != workspace.line_endings {
                    changed_files.extend(
                        old.line_endings
                            .keys()
                            .chain(workspace.line_endings.keys())
                            .filter(|id| old.line_endings.get(id) != workspace.line_endings.get(id))
                            .copied(),
                    );
                }
                workspace.crates = std::mem::take(&mut old.crates);
                workspace.source_root_parent_map = std::mem::take(&mut old.source_root_parent_map);
                *old = workspace;
            } else {
                self.loaded_workspaces
                    .insert(index.clone(), loaded.workspace);
            }
            file_texts.extend(loaded.texts);
        }

        self.apply_base_inputs(file_texts, changed_files)
    }

    pub(super) fn apply_base_inputs(
        &mut self,
        file_texts: Vec<(FileId, Option<String>)>,
        mut changed_files: rustc_hash::FxHashSet<FileId>,
    ) -> anyhow::Result<()> {
        let mut change = ChangeWithProcMacros::default();
        let mut crate_graph = CrateGraphBuilder::default();
        let mut proc_macros = ProcMacrosBuilder::default();
        let mut workspace_crates = Vec::with_capacity(self.loaded_workspaces.len());

        for (workspace_id, ws) in &self.loaded_workspaces {
            let mut variants = BTreeMap::new();
            for settings in self.macro_views(workspace_id, ws) {
                let input = &ws.input;
                let mut graph = input.crate_graph.clone();
                let source = &input.proc_macro_source;
                let mut configured = input.proc_macros.clone();
                for (id, result) in &mut configured {
                    let artifact = result.as_mut().map_err(|err| err.clone()).map(|macros| {
                        let client = source.client().expect("loaded macros have a server");
                        let (_, path) = source.paths[&*id]
                            .as_ref()
                            .expect("loaded macros have a library");
                        let disabled = settings.disabled.get(id).cloned().unwrap_or_default();
                        for m in macros {
                            m.disabled = disabled.iter().any(|v| &**v == m.name.as_str());
                        }
                        ide_db::base_db::ProcMacroLibrary {
                            path: path.clone(),
                            attributes: !settings.no_attributes.contains(id),
                            disabled,
                            server: ide_db::base_db::ProcMacroServer::new(client),
                        }
                    });
                    graph.set_proc_macro(*id, Some(triomphe::Arc::new(artifact)));
                }
                let crate_id_map = crate_graph.extend(graph, &mut ProcMacroPaths::default());
                for (crate_id, proc_macro) in configured {
                    if let Some(crate_id) = crate_id_map.get(&crate_id).copied() {
                        proc_macros.insert(crate_id, proc_macro);
                    }
                }
                variants.insert(settings, crate_id_map);
            }
            workspace_crates.push(variants);
        }

        change.set_crate_graph(crate_graph);
        change.set_proc_macros(proc_macros);
        let db = self.host.raw_database();
        for (file_id, text) in file_texts {
            let known = self
                .loaded_workspaces
                .values()
                .find_map(|ws| ws._vfs.path(file_id))
                .is_some_and(|p| {
                    self.applied_source_roots
                        .get(self.roots.slot(p).0 as usize)
                        .is_some_and(|r| r.path_for_file(&file_id).is_some())
                });
            if !known
                || db.file_text(file_id).text(db).as_ref() != text.as_deref().unwrap_or_default()
            {
                changed_files.insert(file_id);
                change.change_file(file_id, text);
            }
        }

        let mut parents_changed = rustc_hash::FxHashSet::default();
        let roots = self
            .roots
            .configure(&mut self.loaded_workspaces, &mut parents_changed);
        self.base_root_count = roots.len();
        self.apply_source_roots(roots);
        let ids = self.apply_crate_graph(change);
        let db = self.host.raw_database();
        let mut dirty = FxHashMap::default();
        for ((idx, workspace), builders) in self.loaded_workspaces.iter_mut().zip(workspace_crates)
        {
            let mut variants = BTreeMap::new();
            let mut changed_roots = BTreeMap::new();
            for (settings, builders) in builders {
                let crates: FxHashMap<_, _> = builders
                    .values()
                    .map(|id| {
                        let krate = ids[id];
                        (krate, db.crate_revision(krate))
                    })
                    .collect();
                let old = workspace.crates.remove(&settings).unwrap_or_default();
                if crates != old {
                    let roots = crates
                        .keys()
                        .chain(old.keys())
                        .filter(|krate| crates.get(krate) != old.get(krate))
                        .map(|krate| krate.data(db).root_file_id)
                        .collect::<rustc_hash::FxHashSet<_>>();
                    changed_roots.insert(settings.clone(), roots);
                }
                variants.insert(settings, crates);
            }
            workspace.crates = variants;
            if !changed_roots.is_empty() {
                dirty.insert(idx.clone(), changed_roots);
            }
        }
        self.refresh_base_inputs();
        self.recone_session_overlays()?;
        self.inputs_changed(|world, view, macros| {
            let visible = |&id: &FileId| !world.file_is_excluded(id, &view.excluded_paths);
            view.workspaces.iter().map(WorkspaceId::new).any(|i| {
                let workspace = &world.loaded_workspaces[&i];
                parents_changed.contains(&i)
                    || changed_files
                        .iter()
                        .any(|id| workspace._vfs.contains_file(*id) && visible(id))
                    || dirty
                        .get(&i)
                        .and_then(|roots| roots.get(&workspace.macro_settings(macros)))
                        .is_some_and(|roots| roots.iter().any(visible))
            })
        });
        Ok(())
    }

    pub(super) fn apply_crate_graph(&mut self, change: ChangeWithProcMacros) -> CratesIdMap {
        let db = self.host.raw_database_mut();
        ide_db::base_db::salsa::Database::trigger_cancellation(db);
        change
            .apply(db)
            .expect("shared graph change contains a crate graph")
    }

    pub(super) fn base_file_workspaces(
        &self,
        workspaces: &[WorkspaceId],
        normalized: &VfsPath,
        key: &str,
    ) -> Vec<WorkspaceId> {
        self.loaded_workspaces
            .iter()
            .filter(|(index, workspace)| {
                workspace._vfs.file_id(key).is_some()
                    || workspace.scope.covers(normalized)
                    || (workspaces.contains(*index)
                        && common_path_prefix_len(key, &workspace.root_path)
                            == workspace.root_path.len())
            })
            .map(|(id, _)| id.clone())
            .collect()
    }

    pub(super) fn apply_base_file_changes(
        &mut self,
        workspaces: &[WorkspaceId],
        files: Vec<(VfsPath, SharedBaseFileChange)>,
    ) -> anyhow::Result<()> {
        let revision = self.host.raw_database().nonce_and_revision().1;
        let mut change = ChangeWithProcMacros::default();
        let mut applied = false;
        let mut line_endings_changed = false;
        let mut membership = BTreeMap::<SourceRootId, BTreeMap<FileId, Option<VfsPath>>>::new();
        let mut changed_workspaces = rustc_hash::FxHashSet::default();

        for (normalized_path, file) in files {
            let path = &file.path;
            let file_key = normalized_path.to_string();
            let workspace_ids = self.base_file_workspaces(workspaces, &normalized_path, &file_key);
            let file_id = workspace_ids
                .iter()
                .find_map(|idx| self.loaded_workspaces[idx]._vfs.file_id(&file_key));
            if workspace_ids.is_empty() || (file_id.is_none() && !file.exists) {
                continue;
            }
            let db = self.host.raw_database();
            let text_changed = file_id.is_none_or(|id| {
                db.file_text(id).text(db).as_ref() != file.text.as_deref().unwrap_or_default()
            });
            let file_id = file_id.unwrap_or_else(|| self.base_file_ids.resolve(file_key.clone()));

            for index in workspace_ids {
                let workspace = &mut self.loaded_workspaces[&index];
                if text_changed
                    || workspace._vfs.exists(file_id) != file.exists
                    || workspace.line_endings.get(&file_id).copied() != file.line_endings
                {
                    changed_workspaces.insert(index);
                }
                if workspace._vfs.exists(file_id) != file.exists {
                    membership
                        .entry(self.roots.slot(&normalized_path))
                        .or_default()
                        .insert(file_id, file.exists.then(|| path.clone()));
                }
                if workspace.line_endings.get(&file_id).copied() != file.line_endings {
                    line_endings_changed = true;
                }
                workspace.set_disk_file(file_id, &file_key, &file);
            }
            change.change_file(file_id, file.text);
            applied = true;
        }

        for (root_id, files) in membership {
            let current = &self.applied_source_roots[root_id.0 as usize];
            let mut set = FileSet::default();
            for id in current.iter().filter(|id| !files.contains_key(id)) {
                set.insert(id, current.path_for_file(&id).unwrap().clone());
            }
            for (id, path) in files {
                if let Some(path) = path {
                    set.insert(id, path);
                }
            }
            let root = if current.is_library {
                SourceRoot::new_library(set)
            } else {
                SourceRoot::new_local(set)
            };
            self.apply_source_root(root_id.0 as usize, root);
        }
        if applied {
            self.host.apply_change(change);
        }
        let changed =
            line_endings_changed || self.host.raw_database().nonce_and_revision().1 != revision;
        if changed {
            for i in &changed_workspaces {
                self.loaded_workspaces[i].build_inputs = Arc::new(());
            }
            if self
                .session_overlays
                .values()
                .any(|overlay| !overlay.files_by_path.is_empty())
            {
                self.recone_session_overlays()?;
            }
            self.inputs_changed(|_, view, _| {
                view.workspaces
                    .iter()
                    .any(|ws| changed_workspaces.contains(&WorkspaceId::new(ws)))
            });
        }
        Ok(())
    }

    pub(super) fn apply_source_roots(&mut self, roots: Vec<SourceRoot>) {
        let db = self.host.raw_database_mut();
        while self.applied_source_roots.len() > roots.len() {
            let old = self.applied_source_roots.pop().unwrap();
            let id = SourceRootId(self.applied_source_roots.len() as u32);
            let (empty, durability) = if old.is_library {
                (
                    SourceRoot::new_library(FileSet::default()),
                    Durability::MEDIUM,
                )
            } else {
                (SourceRoot::new_local(FileSet::default()), Durability::LOW)
            };
            db.set_source_root_with_durability(id, triomphe::Arc::new(empty), durability);
        }
        let mut local_roots = rustc_hash::FxHashSet::default();
        let mut library_roots = rustc_hash::FxHashSet::default();
        for (index, root) in roots.iter().enumerate() {
            let root_id = SourceRootId(index as u32);
            if root.is_library {
                library_roots.insert(root_id);
            } else {
                local_roots.insert(root_id);
            }
        }

        for (index, root) in roots.into_iter().enumerate() {
            self.apply_source_root(index, root);
        }

        let db = self.host.raw_database_mut();
        if self.applied_local_roots != local_roots {
            LocalRoots::get(db).set_roots(db).to(local_roots.clone());
            self.applied_local_roots = local_roots;
        }
        if self.applied_library_roots != library_roots {
            LibraryRoots::get(db)
                .set_roots(db)
                .to(library_roots.clone());
            self.applied_library_roots = library_roots;
        }
    }

    fn apply_source_root(&mut self, index: usize, root: SourceRoot) {
        let db = self.host.raw_database_mut();
        let root_id = SourceRootId(index as u32);
        let previous = self.applied_source_roots.get(index);
        if previous == Some(&root) {
            return;
        }

        let durability = if root.is_library {
            Durability::MEDIUM
        } else {
            Durability::LOW
        };
        for file_id in root.iter() {
            if previous.is_none_or(|previous| previous.path_for_file(&file_id).is_none()) {
                db.set_file_source_root_with_durability(file_id, root_id, durability);
            }
        }
        db.set_source_root_with_durability(root_id, triomphe::Arc::new(root.clone()), durability);
        if index < self.applied_source_roots.len() {
            self.applied_source_roots[index] = root;
        } else {
            self.applied_source_roots.push(root);
        }
    }
}
