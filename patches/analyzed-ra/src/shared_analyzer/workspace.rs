use super::*;

impl SharedWorld {
    pub(super) fn workspace_index(&self, load_key: &str) -> Option<usize> {
        self.workspace_indexes.get(load_key).copied()
    }

    pub(super) fn proc_macro_reload_keys(
        &self,
        load_keys: &[String],
        config: &SharedAnalyzerConfig,
    ) -> Vec<ProcMacroSpawnKey> {
        let load_config = config.load.to_load_cargo_config();
        let mut keys = Vec::new();
        for load_key in load_keys {
            let Some(&index) = self.workspace_indexes.get(load_key) else {
                continue;
            };
            if let Some(Ok((key, _))) = self.loaded_workspaces[index].proc_macro_client.as_ref()
                && !keys.iter().any(|old| old == key)
            {
                keys.push(key.clone());
            }
            if let Some(Ok(key)) = proc_macro_spawn_key(
                &self.loaded_workspaces[index].workspace,
                &config.cargo_config.extra_env,
                &load_config,
            ) && !keys.iter().any(|old| old == &key)
            {
                keys.push(key);
            }
        }
        keys
    }

    pub(super) fn proc_macro_clients(&self) -> Vec<SharedProcMacroClient> {
        self.loaded_workspaces
            .iter()
            .filter_map(|workspace| workspace.proc_macro_client.as_ref()?.as_ref().ok().cloned())
            .collect()
    }

    pub(super) fn proc_macro_clients_for(
        &self,
        workspace_indexes: &[usize],
    ) -> Vec<Option<anyhow::Result<ProcMacroClient>>> {
        workspace_indexes
            .iter()
            .map(|&index| {
                self.loaded_workspaces[index]
                    .proc_macro_client
                    .as_ref()
                    .map(|result| match result {
                        Ok((_, client)) => Ok(client.as_ref().clone()),
                        Err(error) => Err(anyhow::format_err!("{error}")),
                    })
            })
            .collect()
    }

    pub(super) fn build_data_snapshot(
        &self,
        workspace_indexes: &[usize],
        workspaces: &[ProjectWorkspace],
        build_scripts: &[anyhow::Result<WorkspaceBuildScripts>],
        config: &SharedAnalyzerConfig,
        expected_generation: u64,
        scope: BuildDataScope,
    ) -> anyhow::Result<Option<BuildDataSnapshot>> {
        if self.workspace_generation != expected_generation {
            return Ok(None);
        }
        if workspace_indexes.len() != workspaces.len() || workspaces.len() != build_scripts.len() {
            anyhow::bail!("shared build-data response is inconsistent");
        }

        let mut updated_workspaces = BTreeMap::new();
        for ((&index, workspace), build_scripts) in
            workspace_indexes.iter().zip(workspaces).zip(build_scripts)
        {
            let mut workspace = workspace.clone();
            workspace.set_build_scripts(build_scripts.as_ref().ok().cloned().unwrap_or_default());
            updated_workspaces.insert(index, workspace);
        }

        let load_config = config.load.to_load_cargo_config();
        let mut keys = match &scope {
            BuildDataScope::Normal | BuildDataScope::Rebuild => Vec::new(),
            BuildDataScope::Reload(keys) => keys.clone(),
        };
        match &scope {
            BuildDataScope::Normal => {}
            BuildDataScope::Reload(_) => {
                for workspace in updated_workspaces.values() {
                    if let Some(Ok(key)) = proc_macro_spawn_key(
                        workspace,
                        &config.cargo_config.extra_env,
                        &load_config,
                    ) && !keys.iter().any(|old| old == &key)
                    {
                        keys.push(key);
                    }
                }
            }
            BuildDataScope::Rebuild => {
                for (&index, workspace) in workspace_indexes.iter().zip(workspaces) {
                    if let Some(Ok((key, _))) =
                        self.loaded_workspaces[index].proc_macro_client.as_ref()
                        && !keys.iter().any(|old| old == key)
                    {
                        keys.push(key.clone());
                    }
                    for workspace in [&self.loaded_workspaces[index].workspace, workspace] {
                        if let Some(Ok(key)) = proc_macro_spawn_key(
                            workspace,
                            &config.cargo_config.extra_env,
                            &load_config,
                        ) && !keys.iter().any(|old| old == &key)
                        {
                            keys.push(key);
                        }
                    }
                }
            }
        }

        let mut targets = workspace_indexes.to_vec();
        if !keys.is_empty() {
            for (index, workspace) in self.loaded_workspaces.iter().enumerate() {
                if targets.contains(&index) {
                    continue;
                }
                let shared = workspace
                    .proc_macro_client
                    .as_ref()
                    .and_then(|result| result.as_ref().ok())
                    .is_some_and(|(key, _)| keys.iter().any(|old| old == key))
                    || proc_macro_spawn_key(
                        &workspace.workspace,
                        &config.cargo_config.extra_env,
                        &load_config,
                    )
                    .and_then(Result::ok)
                    .is_some_and(|key| keys.iter().any(|old| old == &key));
                if shared {
                    targets.push(index);
                }
            }
        }
        targets.sort_unstable();

        let workspaces = targets
            .into_iter()
            .map(|index| {
                let workspace = updated_workspaces.remove(&index);
                BuildDataWorkspace {
                    index,
                    build_data_loaded: workspace.is_some()
                        || self.loaded_workspaces[index].input.build_data_loaded,
                    workspace: workspace
                        .unwrap_or_else(|| self.loaded_workspaces[index].workspace.clone()),
                    files: Arc::clone(&self.loaded_workspaces[index]._vfs),
                    proc_macro_client: self.loaded_workspaces[index].proc_macro_client.clone(),
                }
            })
            .collect();
        let operation_keys = match scope {
            BuildDataScope::Normal => None,
            BuildDataScope::Reload(_) => Some((false, keys)),
            BuildDataScope::Rebuild => Some((true, keys)),
        };
        Ok(Some(BuildDataSnapshot {
            generation: self.workspace_generation,
            workspaces,
            operation_keys,
        }))
    }

    pub(super) fn commit_build_data(
        &mut self,
        prepared: &mut PreparedBuildData,
    ) -> anyhow::Result<bool> {
        if self.workspace_generation != prepared.generation
            || prepared.workspaces.iter().any(|prepared| {
                !Arc::ptr_eq(
                    &self.loaded_workspaces[prepared.index]._vfs,
                    &prepared.files,
                )
            })
        {
            return Ok(false);
        }
        for prepared in prepared.workspaces.drain(..) {
            let loaded = &mut self.loaded_workspaces[prepared.index];
            loaded.workspace = prepared.workspace;
            loaded.input.source_root_config = prepared.source_root_config;
            loaded.input.crate_graph = prepared.crate_graph;
            loaded.input.proc_macro_paths = prepared.proc_macro_paths;
            loaded.input.proc_macros = prepared.proc_macros;
            loaded.input.proc_macros_loaded = prepared.proc_macros_loaded;
            loaded.input.build_data_loaded = prepared.build_data_loaded;
            loaded.proc_macro_client = prepared.proc_macro_client;
            loaded.summary.proc_macro_server = loaded
                .proc_macro_client
                .as_ref()
                .is_some_and(|result| result.is_ok());
        }

        self.apply_base_inputs(Vec::new(), Default::default())?;
        Ok(true)
    }

    fn proc_macro_indexes(
        &self,
        workspace_indexes: &[usize],
        reload_keys: Option<&[ProcMacroSpawnKey]>,
        config: Option<&SharedAnalyzerConfig>,
    ) -> Vec<usize> {
        let Some(keys) = reload_keys else {
            return workspace_indexes.to_vec();
        };
        let mut indexes = self
            .loaded_workspaces
            .iter()
            .enumerate()
            .filter_map(|(index, workspace)| {
                let client_key = workspace
                    .proc_macro_client
                    .as_ref()
                    .and_then(|result| result.as_ref().ok())
                    .map(|(key, _)| key);
                let workspace_key = config.and_then(|config| {
                    let load_config = config.load.to_load_cargo_config();
                    proc_macro_spawn_key(
                        &workspace.workspace,
                        &config.cargo_config.extra_env,
                        &load_config,
                    )
                    .and_then(Result::ok)
                });
                (client_key.is_some_and(|key| keys.iter().any(|old| old == key))
                    || workspace_key
                        .as_ref()
                        .is_some_and(|key| keys.iter().any(|old| old == key)))
                .then_some(index)
            })
            .collect::<Vec<_>>();
        for &index in workspace_indexes {
            if !indexes.contains(&index) {
                indexes.push(index);
            }
        }
        indexes.sort_unstable();
        indexes
    }

    pub(super) fn build_data_pending(&self, workspace_indexes: &[usize]) -> bool {
        workspace_indexes.iter().any(|&index| {
            self.loaded_workspaces
                .get(index)
                .is_some_and(|workspace| !workspace.input.build_data_loaded)
        })
    }

    pub(super) fn proc_macros_pending(
        &self,
        workspace_indexes: &[usize],
        reload_keys: Option<&[ProcMacroSpawnKey]>,
        config: Option<&SharedAnalyzerConfig>,
    ) -> bool {
        self.proc_macro_indexes(workspace_indexes, reload_keys, config)
            .into_iter()
            .any(|index| {
                let Some(workspace) = self.loaded_workspaces.get(index) else {
                    return false;
                };
                workspace.input.build_data_loaded && !workspace.input.proc_macros_loaded
            })
    }

    pub(super) fn proc_macro_load_request(
        &self,
        workspace_indexes: &[usize],
        ignored_proc_macros: &[(Box<str>, Vec<Box<str>>)],
        reload_keys: Option<&[ProcMacroSpawnKey]>,
        config: Option<&SharedAnalyzerConfig>,
    ) -> Option<SharedProcMacroLoadRequest> {
        let workspace_indexes = self.proc_macro_indexes(workspace_indexes, reload_keys, config);
        let workspaces = workspace_indexes
            .iter()
            .filter_map(|&index| {
                let workspace = self.loaded_workspaces.get(index)?;
                let pending =
                    workspace.input.build_data_loaded && !workspace.input.proc_macros_loaded;
                pending.then(|| SharedProcMacroWorkspace {
                    index,
                    client: workspace.proc_macro_client.as_ref().map(|client| {
                        client
                            .as_ref()
                            .map(|(_, client)| client.as_ref().clone())
                            .map_err(Clone::clone)
                    }),
                    paths: workspace.input.proc_macro_paths.clone(),
                })
            })
            .collect::<Vec<_>>();
        (!workspaces.is_empty()).then(|| SharedProcMacroLoadRequest {
            generation: self.workspace_generation,
            workspaces,
            ignored_proc_macros: ignored_proc_macros.to_vec(),
        })
    }

    pub(super) fn commit_proc_macro_load(
        &mut self,
        response: SharedProcMacroLoadResponse,
    ) -> anyhow::Result<bool> {
        if response.generation != self.workspace_generation {
            return Ok(false);
        }
        if response.workspaces.is_empty() {
            return Ok(true);
        }
        for (index, proc_macros) in response.workspaces {
            let Some(workspace) = self.loaded_workspaces.get_mut(index) else {
                return Ok(false);
            };
            workspace.input.proc_macros = proc_macros;
            workspace.input.proc_macros_loaded = true;
        }

        self.apply_base_inputs(Vec::new(), Default::default())?;
        Ok(true)
    }

    pub(super) fn inputs_changed(&self, affected: impl Fn(&WorkspaceUpdate) -> bool) {
        self.input_generation.fetch_add(1, Ordering::SeqCst);
        for view in self
            .workspace_updates
            .values()
            .filter(|view| affected(view))
        {
            view.generation.fetch_add(1, Ordering::SeqCst);
            _ = view.sender.try_send(());
        }
    }

    pub(super) fn access(&self) -> Arc<SharedWorldAccess> {
        Arc::clone(&self.access)
    }

    pub(super) fn base_file_access(&self) -> Arc<Mutex<()>> {
        Arc::clone(&self.base_file_access)
    }

    pub(super) fn workspace_generation(&self) -> u64 {
        self.workspace_generation
    }

    pub(super) fn load_workspace(
        source: SharedAnalyzerWorkspaceLoadSource,
        config: &SharedAnalyzerConfig,
        progress: &(dyn Fn(String) + Sync),
    ) -> anyhow::Result<(String, ProjectWorkspace)> {
        match source {
            SharedAnalyzerWorkspaceLoadSource::Project(project) => {
                let load_key = shared_project_key(&project);
                let workspace = match project {
                    crate::config::LinkedProject::ProjectManifest(manifest) => {
                        ProjectWorkspace::load(manifest, &config.cargo_config, progress)?
                    }
                    crate::config::LinkedProject::InlineProjectJson(project) => {
                        ProjectWorkspace::load_inline(project, &config.cargo_config, progress)
                    }
                };
                Ok((load_key, workspace))
            }
            SharedAnalyzerWorkspaceLoadSource::DetachedFile(file) => {
                let load_key = shared_detached_file_key(&file);
                let workspace =
                    ProjectWorkspace::load_detached_files(vec![file], &config.cargo_config)
                        .into_iter()
                        .next()
                        .ok_or_else(|| {
                            anyhow::format_err!("detached file did not produce a workspace")
                        })??;
                Ok((load_key, workspace))
            }
        }
    }

    pub(super) fn prepare_workspace_load(
        source: SharedAnalyzerWorkspaceLoadSource,
        config: &SharedAnalyzerConfig,
        base_file_ids: &SharedBaseFileIds,
        progress: &(dyn Fn(String) + Sync),
    ) -> anyhow::Result<PreparedWorkspaceLoad> {
        let (load_key, workspace) = Self::load_workspace(source, config, progress)?;
        Self::prepare_loaded_workspace(
            load_key,
            workspace,
            config,
            &[],
            metadata_proc_macro_state(config),
            base_file_ids,
        )
    }

    pub(super) fn prepare_loaded_workspace(
        load_key: String,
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
        let (proc_macro_client, proc_macro_server) =
            if proc_macro_state != ProcMacroLoadState::Disabled {
                match spawn_proc_macro_server(
                    &workspace,
                    &config.cargo_config.extra_env,
                    &load_config,
                    rejected_proc_macro_clients,
                ) {
                    Some(Ok((key, client))) => (
                        Some(Ok((key, Arc::clone(&client)))),
                        Some(Ok(client.as_ref().clone())),
                    ),
                    Some(Err(error)) => (Some(Err(error.clone())), Some(Err(error))),
                    None => (None, None),
                }
            } else {
                (None, None)
            };
        let session_workspace = workspace.clone();
        let loaded = load_workspace_change(
            workspace,
            &config.cargo_config.extra_env,
            &load_config,
            &config.load.key.ignored_proc_macros,
            proc_macro_server,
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

        Ok(PreparedWorkspaceLoad {
            root_key: load_key,
            summary: WorkspaceSummary {
                root: summary_root,
                manifest: manifest_path,
                packages,
                files,
                proc_macro_server,
            },
            workspace: session_workspace,
            loaded,
            line_endings,
            proc_macro_client,
            proc_macros_loaded,
            build_data_loaded: !config.load.key.load_out_dirs_from_check,
        })
    }

    pub(super) fn invalidate_proc_macro_groups(
        &mut self,
        workspace_indexes: &[usize],
        reload_keys: &[ProcMacroSpawnKey],
        config: &SharedAnalyzerConfig,
    ) {
        let load_config = config.load.to_load_cargo_config();
        let proc_macro_state = metadata_proc_macro_state(config);
        for (index, workspace) in self.loaded_workspaces.iter_mut().enumerate() {
            if workspace_indexes.contains(&index) {
                continue;
            }
            let shared = workspace
                .proc_macro_client
                .as_ref()
                .and_then(|result| result.as_ref().ok())
                .is_some_and(|(key, _)| reload_keys.iter().any(|old| old == key))
                || proc_macro_spawn_key(
                    &workspace.workspace,
                    &config.cargo_config.extra_env,
                    &load_config,
                )
                .and_then(Result::ok)
                .is_some_and(|key| reload_keys.iter().any(|old| old == &key));
            if !shared {
                continue;
            }
            workspace.input.proc_macros = collect_proc_macros(
                &None,
                workspace.input.proc_macro_paths.clone(),
                &config.load.key.ignored_proc_macros,
                proc_macro_state,
                &|_| {},
            );
            workspace.input.proc_macros_loaded = proc_macro_state
                != ProcMacroLoadState::NotYetBuilt
                || workspace.input.proc_macro_paths.is_empty();
            workspace.proc_macro_client = None;
            workspace.summary.proc_macro_server = false;
        }
    }

    pub(super) fn commit_workspace_batch(
        &mut self,
        loaded: Vec<PreparedWorkspaceLoad>,
        reload_keys: &[ProcMacroSpawnKey],
        config: &SharedAnalyzerConfig,
    ) -> anyhow::Result<Vec<usize>> {
        let revision = self.host.raw_database().nonce_and_revision().1;
        let mut changed_files = rustc_hash::FxHashSet::default();
        let mut indexes = Vec::with_capacity(loaded.len());
        let mut file_texts = Vec::new();
        for loaded in loaded {
            if let Some(&index) = self.workspace_indexes.get(&loaded.root_key) {
                let old_files = Arc::clone(&self.loaded_workspaces[index]._vfs);
                let old_line_endings = Arc::clone(&self.loaded_workspaces[index].line_endings);
                let (workspace, texts) = self.remap_workspace_load(loaded);
                let mut workspace = workspace;
                self.preserve_workspace_files(&mut workspace, &old_files, &old_line_endings);
                let old = &mut self.loaded_workspaces[index];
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
                file_texts.extend(texts);
                indexes.push(index);
            } else {
                let root_key = loaded.root_key.clone();
                let (workspace, texts) = self.remap_workspace_load(loaded);
                let index = self.loaded_workspaces.len();
                self.workspace_indexes.insert(root_key, index);
                self.loaded_workspaces.push(workspace);
                file_texts.extend(texts);
                indexes.push(index);
            }
        }

        self.invalidate_proc_macro_groups(&indexes, reload_keys, config);
        self.apply_base_inputs(file_texts, changed_files)?;
        if self.host.raw_database().nonce_and_revision().1 != revision {
            self.workspace_generation = self.workspace_generation.wrapping_add(1);
        }
        Ok(indexes)
    }

    pub(super) fn commit_workspace(
        &mut self,
        loaded: PreparedWorkspaceLoad,
    ) -> anyhow::Result<usize> {
        if let Some(&index) = self.workspace_indexes.get(&loaded.root_key) {
            return Ok(index);
        }
        let root_key = loaded.root_key.clone();
        let (workspace, file_texts) = self.remap_workspace_load(loaded);
        let index = self.loaded_workspaces.len();
        self.workspace_indexes.insert(root_key, index);
        self.loaded_workspaces.push(workspace);

        self.apply_base_inputs(file_texts, Default::default())?;
        self.workspace_generation = self.workspace_generation.wrapping_add(1);
        Ok(index)
    }

    fn remap_workspace_load(
        &self,
        loaded: PreparedWorkspaceLoad,
    ) -> (LoadedWorkspace, Vec<(FileId, Option<String>)>) {
        let files = LoadedWorkspaceFiles::from_vfs(&loaded.loaded.vfs, &loaded.loaded.file_id_map);
        let file_texts = loaded.loaded.file_texts;
        let line_endings = Arc::new(loaded.line_endings);

        (
            LoadedWorkspace {
                build_inputs: Arc::new(()),
                immutable: loaded.loaded.immutable,
                crates: Default::default(),
                summary: loaded.summary,
                root_path: path_key(&VfsPath::from(
                    loaded.workspace.workspace_root().to_path_buf(),
                )),
                workspace: loaded.workspace,
                input: LoadedWorkspaceInput {
                    source_root_config: loaded.loaded.source_root_config,
                    crate_graph: loaded.loaded.crate_graph,
                    proc_macro_paths: loaded.loaded.proc_macro_paths,
                    proc_macros: loaded.loaded.proc_macros,
                    proc_macros_loaded: loaded.proc_macros_loaded,
                    build_data_loaded: loaded.build_data_loaded,
                },
                _vfs: Arc::new(files),
                line_endings,
                source_root_parent_map: Default::default(),
                proc_macro_client: loaded.proc_macro_client,
            },
            file_texts,
        )
    }

    fn preserve_workspace_files(
        &self,
        workspace: &mut LoadedWorkspace,
        old_files: &LoadedWorkspaceFiles,
        old_line_endings: &BTreeMap<FileId, LineEndings>,
    ) {
        let files = Arc::make_mut(&mut workspace._vfs);
        let line_endings = Arc::make_mut(&mut workspace.line_endings);
        for (&file_id, file) in &old_files.files_by_id {
            if !files.contains_file(file_id) {
                files.insert(file_id, file.key.clone(), file.path.clone(), file.exists);
                if let Some(&endings) = old_line_endings.get(&file_id) {
                    line_endings.insert(file_id, endings);
                }
            }
        }

        workspace.summary.files = files.files_by_id.len();
    }

    fn apply_base_inputs(
        &mut self,
        file_texts: Vec<(FileId, Option<String>)>,
        mut changed_files: rustc_hash::FxHashSet<FileId>,
    ) -> anyhow::Result<()> {
        let mut change = ChangeWithProcMacros::default();
        let mut crate_graph = CrateGraphBuilder::default();
        let mut proc_macros = ProcMacrosBuilder::default();
        let mut workspace_crates = Vec::with_capacity(self.loaded_workspaces.len());

        for input in self
            .loaded_workspaces
            .iter()
            .map(|workspace| &workspace.input)
        {
            let mut proc_macro_paths = ProcMacroPaths::default();
            let crate_id_map = crate_graph.extend(input.crate_graph.clone(), &mut proc_macro_paths);
            for (crate_id, proc_macro) in &input.proc_macros {
                if let Some(crate_id) = crate_id_map.get(crate_id).copied() {
                    proc_macros.insert(crate_id, proc_macro.clone());
                }
            }
            workspace_crates.push(crate_id_map);
        }

        change.set_crate_graph(crate_graph);
        change.set_proc_macros(proc_macros);
        let db = self.host.raw_database();
        for (file_id, text) in file_texts {
            let known = self
                .loaded_workspaces
                .iter()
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

        let mut parents_changed = BTreeSet::new();
        let roots = self
            .roots
            .configure(&mut self.loaded_workspaces, &mut parents_changed);
        self.base_root_count = roots.len();
        self.apply_source_roots(roots);
        let ids = self.apply_crate_graph(change);
        let db = self.host.raw_database();
        let mut dirty = FxHashMap::<usize, rustc_hash::FxHashSet<FileId>>::default();
        for (idx, (workspace, builders)) in self
            .loaded_workspaces
            .iter_mut()
            .zip(workspace_crates)
            .enumerate()
        {
            let crates: FxHashMap<_, _> = builders
                .values()
                .map(|id| {
                    let krate = ids[id];
                    (krate, db.crate_revision(krate))
                })
                .collect();
            if crates != workspace.crates {
                for krate in crates.keys().chain(workspace.crates.keys()) {
                    if crates.get(krate) != workspace.crates.get(krate) {
                        dirty
                            .entry(idx)
                            .or_default()
                            .insert(krate.data(db).root_file_id);
                    }
                }
                workspace.crates = crates;
            }
            for &id in &changed_files {
                if workspace._vfs.contains_file(id) {
                    dirty.entry(idx).or_default().insert(id);
                }
            }
        }
        self.refresh_base_inputs();
        self.recone_session_overlays()?;
        self.inputs_changed(|view| {
            view.workspace_indexes.iter().any(|i| {
                parents_changed.contains(i)
                    || dirty.get(i).is_some_and(|files| {
                        files
                            .iter()
                            .any(|&id| !self.file_is_excluded(id, &view.excluded_paths))
                    })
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
        workspaces: &[usize],
        path: &VfsPath,
        normalized: &VfsPath,
        key: &str,
    ) -> Vec<usize> {
        self.loaded_workspaces
            .iter()
            .enumerate()
            .filter_map(|(index, workspace)| {
                (workspace._vfs.file_id(key).is_some()
                    || source_root_for_path(&workspace.input.source_root_config, path).is_some()
                    || source_root_for_path(&workspace.input.source_root_config, normalized)
                        .is_some()
                    || (workspaces.contains(&index)
                        && common_path_prefix_len(key, &workspace.root_path)
                            == workspace.root_path.len()))
                .then_some(index)
            })
            .collect()
    }

    pub(super) fn apply_base_file_changes(
        &mut self,
        workspaces: &[usize],
        files: Vec<(VfsPath, SharedBaseFileChange)>,
    ) -> anyhow::Result<bool> {
        let revision = self.host.raw_database().nonce_and_revision().1;
        let mut change = ChangeWithProcMacros::default();
        let mut applied = false;
        let mut line_endings_changed = false;
        let mut membership = BTreeMap::<SourceRootId, BTreeMap<FileId, Option<VfsPath>>>::new();
        let mut changed_workspaces = BTreeSet::new();

        for (normalized_path, file) in files {
            let path = &file.path;
            let file_key = normalized_path.to_string();
            let workspace_indexes =
                self.base_file_workspaces(workspaces, path, &normalized_path, &file_key);
            let file_id = workspace_indexes
                .iter()
                .find_map(|&idx| self.loaded_workspaces[idx]._vfs.file_id(&file_key));
            if workspace_indexes.is_empty() || (file_id.is_none() && !file.exists) {
                continue;
            }
            let db = self.host.raw_database();
            let text_changed = file_id.is_none_or(|id| {
                db.file_text(id).text(db).as_ref() != file.text.as_deref().unwrap_or_default()
            });
            let file_id = file_id.unwrap_or_else(|| self.base_file_ids.resolve(file_key.clone()));

            for index in workspace_indexes {
                let workspace = &mut self.loaded_workspaces[index];
                if text_changed
                    || workspace._vfs.exists(file_id) != file.exists
                    || workspace.line_endings.get(&file_id).copied() != file.line_endings
                {
                    changed_workspaces.insert(index);
                }
                if workspace._vfs.exists(file_id) != file.exists {
                    let files = Arc::make_mut(&mut workspace._vfs);
                    if files.contains_file(file_id) {
                        files.set_exists(file_id, file.exists);
                    } else {
                        files.insert(
                            file_id,
                            Arc::from(file_key.as_str()),
                            path.clone(),
                            file.exists,
                        );
                    }
                    membership
                        .entry(self.roots.slot(&normalized_path))
                        .or_default()
                        .insert(file_id, file.exists.then(|| path.clone()));
                }
                if workspace.line_endings.get(&file_id).copied() != file.line_endings {
                    let endings = Arc::make_mut(&mut workspace.line_endings);
                    if let Some(value) = file.line_endings {
                        endings.insert(file_id, value);
                    } else {
                        endings.remove(&file_id);
                    }
                    line_endings_changed = true;
                }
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
            for &i in &changed_workspaces {
                self.loaded_workspaces[i].build_inputs = Arc::new(());
            }
            if self
                .session_overlays
                .values()
                .any(|overlay| !overlay.files_by_path.is_empty())
            {
                self.recone_session_overlays()?;
            }
            self.inputs_changed(|view| {
                view.workspace_indexes
                    .iter()
                    .any(|index| changed_workspaces.contains(index))
            });
        }
        Ok(changed)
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
