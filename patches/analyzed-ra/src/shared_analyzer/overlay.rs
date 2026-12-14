use super::*;

fn write_overlay_text(db: &mut dyn SourceDatabase, file: FileId, root: SourceRootId, text: &str) {
    let durability = if db.source_root(root).source_root(db).is_library {
        Durability::HIGH
    } else {
        Durability::LOW
    };
    db.set_file_text_with_durability(file, text, durability);
}

#[derive(Clone, Debug, Default)]
pub(super) struct ActiveSessionOverlay {
    pub(super) macros: MacroSettings,
    pub(super) workspaces: Vec<WorkspaceId>,
    pub(super) open_files: BTreeSet<String>,
    pub(super) files_by_path: BTreeMap<String, ActiveOverlayFile>,
    pub(super) layer: FileLayer,
    pub(super) crates: BTreeMap<ide::Crate, FileId>,
    pub(super) visible_crates: rustc_hash::FxHashSet<ide::Crate>,
    pub(super) view: OnceLock<Arc<ide_db::base_db::CrateView>>,
}

struct OverlayGraph {
    graph: CrateGraphBuilder,
    proc_macros: ProcMacrosBuilder,
    overlays: BTreeMap<(u64, ide::Crate), CrateBuilderId>,
}

impl ActiveSessionOverlay {
    pub(super) fn file_ids(&self) -> impl Iterator<Item = FileId> + '_ {
        self.layer.0.files_by_id.keys().copied()
    }
}

struct PreparedOverlayFile {
    base_file: Option<FileId>,
    base_source_root: SourceRootId,
    path: VfsPath,
    pub(super) display_path: VfsPath,
    pub(super) text: triomphe::Arc<str>,
    pub(super) line_endings: LineEndings,
    is_open: bool,
}

enum PreparedSessionOverlay {
    Update(Vec<(VfsPath, String, LineEndings)>),
    Rebuild(BTreeMap<String, PreparedOverlayFile>),
}

#[derive(Clone, Debug)]
pub(super) struct ActiveOverlayFile {
    pub(super) overlay_file: FileId,
    pub(super) base_source_root: SourceRootId,
    path: VfsPath,
    pub(super) display_path: VfsPath,
    pub(super) text: triomphe::Arc<str>,
    pub(super) line_endings: LineEndings,
}

impl SharedAnalyzerRuntime {
    pub(crate) fn sync_open_files(
        &self,
        files: Vec<(VfsPath, String, LineEndings)>,
        force_rebuild: bool,
    ) -> anyhow::Result<SharedOverlaySync> {
        let _overlay_update = self
            .session
            .access
            .overlay_update
            .lock()
            .expect("shared overlay update mutex poisoned");
        let _read = self.session.access.read(self.session_id(), false);
        let files = {
            let world =
                self.session.world.lock().map_err(|error| {
                    anyhow::format_err!("shared world mutex is poisoned: {error}")
                })?;
            let overlay_needed = files.iter().any(|(path, text, line_endings)| {
                let source_path = normalize_vfs_path(path);
                let Some(base_file) = world
                    .base_file(self.workspace_ids(), &source_path)
                    .filter(|&file_id| world.base_file_exists(self.workspace_ids(), file_id))
                else {
                    return world
                        .source_root_for_path(self.workspace_ids(), &source_path)
                        .is_some();
                };
                let db = world.host.raw_database();
                db.file_text(base_file).text(db).as_ref() != text.as_str()
                    || world.base_line_endings(self.workspace_ids(), base_file)
                        != Some(*line_endings)
            });
            if !overlay_needed {
                if world
                    .session_overlays
                    .get(&self.session_id())
                    .is_none_or(|overlay| overlay.files_by_path.is_empty())
                {
                    self.refresh_session_cache(&world);
                    return Ok(SharedOverlaySync::default());
                }
                PreparedSessionOverlay::Rebuild(BTreeMap::new())
            } else if !force_rebuild
                && world.can_update_session_overlay(self.session_id(), self.workspace_ids(), &files)
            {
                PreparedSessionOverlay::Update(files)
            } else {
                let files = world.prepare_session_overlay_files(
                    self.session_id(),
                    self.workspace_ids(),
                    files,
                )?;
                if !force_rebuild
                    && !world.session_overlay_changed(
                        self.session_id(),
                        self.workspace_ids(),
                        &files,
                    )
                {
                    self.refresh_session_cache(&world);
                    return Ok(SharedOverlaySync::default());
                }
                PreparedSessionOverlay::Rebuild(files)
            }
        };
        let _write = self.file_writer();
        let mut world = self
            .session
            .world
            .lock()
            .map_err(|error| anyhow::format_err!("shared world mutex is poisoned: {error}"))?;
        let sync = match files {
            PreparedSessionOverlay::Update(files) => {
                world.update_session_overlay(self.session_id(), files)
            }
            PreparedSessionOverlay::Rebuild(files) => world.sync_session_overlay(
                self.session_id(),
                self.workspace_ids(),
                files,
                force_rebuild,
            )?,
        };
        if sync.changed {
            self.session
                .overlay_generation
                .fetch_add(1, Ordering::SeqCst);
            ide_db::gc::changed();
        }
        self.refresh_session_cache(&world);
        Ok(sync)
    }

    pub(super) fn file_writer(&self) -> SharedAnalyzerWritePermit {
        self.session
            .access
            .write(&self.session.world, Some(self.session_id()))
    }
}

impl SharedWorld {
    fn can_update_session_overlay(
        &self,
        session_id: u64,
        workspaces: &[WorkspaceId],
        files: &[(VfsPath, String, LineEndings)],
    ) -> bool {
        let Some(overlay) = self.session_overlays.get(&session_id) else {
            return false;
        };
        if overlay.workspaces != workspaces || overlay.open_files.is_empty() {
            return false;
        }
        let keys: BTreeSet<_> = files.iter().map(|(path, _, _)| path_key(path)).collect();
        if keys == overlay.open_files {
            return true;
        }
        overlay.open_files.is_subset(&keys)
            && keys.difference(&overlay.open_files).all(|key| {
                overlay.files_by_path.get(key).is_some_and(|file| {
                    overlay.open_files.iter().any(|old| {
                        overlay.files_by_path[old].base_source_root == file.base_source_root
                    })
                })
            })
    }

    fn update_session_overlay(
        &mut self,
        session_id: u64,
        files: Vec<(VfsPath, String, LineEndings)>,
    ) -> SharedOverlaySync {
        let overlay = self
            .session_overlays
            .get_mut(&session_id)
            .expect("shared analyzer session overlay must exist");
        let mut change = ChangeWithProcMacros::default();
        let mut changed = false;
        for (path, text, line_endings) in files {
            let key = path_key(&path);
            let file = overlay
                .files_by_path
                .get_mut(&key)
                .expect("shared analyzer overlay file must exist");
            changed |= overlay.open_files.insert(key);
            if path != file.display_path {
                let mapped = Arc::make_mut(&mut overlay.layer.0)
                    .files_by_id
                    .get_mut(&file.overlay_file)
                    .expect("overlay file must be mapped");
                mapped.path = path.clone();
                file.display_path = path;
                changed = true;
            }
            if file.text.as_ref() != text {
                file.text = triomphe::Arc::from(text.as_str());
                change.change_file(file.overlay_file, Some(text));
                changed = true;
            }
            if file.line_endings != line_endings {
                file.line_endings = line_endings;
                Arc::make_mut(&mut overlay.layer.1).insert(file.overlay_file, line_endings);
                changed = true;
            }
        }
        if changed {
            self.host.apply_change(change);
        }
        SharedOverlaySync {
            changed,
            removed_files: Vec::new(),
        }
    }

    fn session_overlay_changed(
        &self,
        session_id: u64,
        workspaces: &[WorkspaceId],
        files: &BTreeMap<String, PreparedOverlayFile>,
    ) -> bool {
        let db = self.host.raw_database();
        let overlay_needed = files.values().filter(|file| file.is_open).any(|file| {
            file.base_file.is_none_or(|base_file| {
                db.file_text(base_file).text(db) != &file.text
                    || self.base_line_endings(workspaces, base_file) != Some(file.line_endings)
            })
        });
        let old_overlay = self.session_overlays.get(&session_id);
        if !overlay_needed {
            return old_overlay.is_some_and(|overlay| !overlay.files_by_path.is_empty());
        }

        let expected_open_files = files.values().filter(|file| file.is_open).count();
        let Some(old_overlay) = old_overlay else {
            return true;
        };
        if old_overlay.files_by_path.len() != files.len()
            || old_overlay.open_files.len() != expected_open_files
        {
            return true;
        }

        files.iter().any(|(key, file)| {
            let active_changed = old_overlay.files_by_path.get(key).is_none_or(|active| {
                active.text != file.text
                    || active.line_endings != file.line_endings
                    || active.path != file.path
                    || active.display_path != file.display_path
                    || active.base_source_root != file.base_source_root
            });
            let open_changed = old_overlay.open_files.contains(key) != file.is_open;
            active_changed || open_changed
        })
    }

    fn sync_session_overlay(
        &mut self,
        session_id: u64,
        workspaces: &[WorkspaceId],
        files: BTreeMap<String, PreparedOverlayFile>,
        force_rebuild: bool,
    ) -> anyhow::Result<SharedOverlaySync> {
        if !force_rebuild && !self.session_overlay_changed(session_id, workspaces, &files) {
            return Ok(SharedOverlaySync::default());
        }

        let db = self.host.raw_database();
        let overlay_needed = files.values().filter(|file| file.is_open).any(|file| {
            file.base_file.is_none_or(|base_file| {
                db.file_text(base_file).text(db) != &file.text
                    || self.base_line_endings(workspaces, base_file) != Some(file.line_endings)
            })
        });
        let files = if overlay_needed {
            files
        } else {
            BTreeMap::new()
        };

        let old_overlay = self
            .session_overlays
            .remove(&session_id)
            .unwrap_or_default();
        let removed = old_overlay
            .files_by_path
            .iter()
            .filter(|(key, _)| !files.contains_key(*key))
            .map(|(key, file)| (key.clone(), file.overlay_file))
            .collect::<Vec<_>>();
        let mut overlay = ActiveSessionOverlay {
            macros: old_overlay.macros,
            workspaces: workspaces.to_vec(),
            ..ActiveSessionOverlay::default()
        };

        for (key, file) in files {
            let old_file = old_overlay.files_by_path.get(&key);
            let overlay_file = old_file
                .map(|file| file.overlay_file)
                .unwrap_or_else(|| self.allocate_overlay_file_id(&key));
            if old_file.is_some_and(|old| old.text != file.text) {
                self.applied_overlay_files.remove(&overlay_file);
            }
            if file.is_open {
                overlay.open_files.insert(key.clone());
            }
            let paths = Arc::make_mut(&mut overlay.layer.0);
            paths.insert(
                overlay_file,
                Arc::from(key.as_str()),
                file.display_path.clone(),
                true,
            );
            Arc::make_mut(&mut overlay.layer.1).insert(overlay_file, file.line_endings);
            overlay.files_by_path.insert(
                key,
                ActiveOverlayFile {
                    overlay_file,
                    base_source_root: file.base_source_root,
                    path: file.path,
                    display_path: file.display_path,
                    text: file.text,
                    line_endings: file.line_endings,
                },
            );
        }
        self.populate_overlay_crates(&mut overlay)?;

        self.session_overlays.insert(session_id, overlay);
        let removed_file_ids = self.rebuild_overlay_inputs(removed)?;

        Ok(SharedOverlaySync {
            changed: true,
            removed_files: removed_file_ids,
        })
    }

    fn prepare_session_overlay_files(
        &self,
        session_id: u64,
        workspaces: &[WorkspaceId],
        files: Vec<(VfsPath, String, LineEndings)>,
    ) -> anyhow::Result<BTreeMap<String, PreparedOverlayFile>> {
        let open_files = files
            .into_iter()
            .map(|(path, text, line_endings)| {
                let source_path = normalize_vfs_path(&path);
                (
                    source_path.to_string(),
                    (source_path, path, text, line_endings),
                )
            })
            .collect::<BTreeMap<_, _>>();
        let mut required_files = BTreeMap::<String, (Option<FileId>, SourceRootId, VfsPath)>::new();
        let db = self.host.raw_database();
        let settings = &self.session_overlays[&session_id].macros;
        let view_workspaces = self.loaded_workspaces_in(workspaces).collect::<Vec<_>>();

        for (key, (source_path, _, _, _)) in &open_files {
            let base_file = self
                .base_file(workspaces, source_path)
                .filter(|&file_id| self.base_file_exists(workspaces, file_id));
            let base_source_root = match base_file {
                Some(base_file) => self.source_root_for_file(base_file)?,
                None => {
                    let Some((source_root, _)) = self.source_root_for_path(workspaces, source_path)
                    else {
                        continue;
                    };
                    source_root
                }
            };
            required_files.entry(key.clone()).or_insert((
                base_file,
                base_source_root,
                source_path.clone(),
            ));

            let seed_crates = view_workspaces
                .iter()
                .flat_map(|ws| ws.crates_for(settings).keys().copied())
                .filter(|krate| {
                    self.source_root_for_file(krate.data(db).root_file_id).ok()
                        == Some(base_source_root)
                });
            for krate in seed_crates {
                for krate in krate.transitive_rev_deps(db) {
                    let root_file = krate.data(db).root_file_id;
                    if !view_workspaces
                        .iter()
                        .any(|workspace| workspace.crates_for(settings).contains_key(&krate))
                    {
                        continue;
                    }
                    let source_root_id = self.source_root_for_file(root_file)?;
                    let source_root = db.source_root(source_root_id).source_root(db);

                    for file_id in source_root.iter() {
                        let Some(path) = source_root.path_for_file(&file_id).cloned() else {
                            continue;
                        };
                        let key = view_workspaces
                            .iter()
                            .find_map(|workspace| workspace._vfs.files_by_id.get(&file_id))
                            .map_or_else(|| path_key(&path), |file| file.key.to_string());
                        required_files
                            .entry(key)
                            .or_insert((Some(file_id), source_root_id, path));
                    }
                }
            }
        }

        let mut prepared = BTreeMap::new();
        for (key, (base_file, base_source_root, path)) in required_files {
            if let Some((_, display_path, text, line_endings)) = open_files.get(&key) {
                prepared.insert(
                    key,
                    PreparedOverlayFile {
                        base_file,
                        base_source_root,
                        path,
                        display_path: display_path.clone(),
                        text: triomphe::Arc::from(text.as_str()),
                        line_endings: *line_endings,
                        is_open: true,
                    },
                );
                continue;
            }

            let Some(base_file) = base_file else {
                continue;
            };
            let text = db.file_text(base_file).text(db).clone();
            let line_endings = self
                .base_line_endings(workspaces, base_file)
                .unwrap_or(LineEndings::Unix);
            prepared.insert(
                key,
                PreparedOverlayFile {
                    base_file: Some(base_file),
                    base_source_root,
                    path: path.clone(),
                    display_path: path,
                    text,
                    line_endings,
                    is_open: false,
                },
            );
        }

        Ok(prepared)
    }

    fn populate_overlay_crates(&self, overlay: &mut ActiveSessionOverlay) -> anyhow::Result<()> {
        let db = self.host.raw_database();

        for &krate in self
            .loaded_workspaces_in(&overlay.workspaces)
            .flat_map(|ws| ws.crates_for(&overlay.macros).keys())
        {
            let root_file = krate.data(db).root_file_id;
            let source_root_id = self.source_root_for_file(root_file)?;
            let source_root = db.source_root(source_root_id).source_root(db);

            let Some(root_key) = source_root.path_for_file(&root_file).map(path_key) else {
                continue;
            };
            let Some(root_overlay_file) = overlay
                .files_by_path
                .get(&root_key)
                .map(|file| file.overlay_file)
            else {
                continue;
            };
            overlay.crates.insert(krate, root_overlay_file);
        }

        Ok(())
    }

    pub(super) fn rebuild_overlay_inputs(
        &mut self,
        removed: Vec<(String, FileId)>,
    ) -> anyhow::Result<Vec<FileId>> {
        let source_roots = self.overlay_source_roots()?;
        let mut change = ChangeWithProcMacros::default();
        let graph = self.overlay_crate_graph()?;
        change.set_crate_graph(graph.graph);
        change.set_proc_macros(graph.proc_macros);
        self.apply_source_roots(source_roots);
        let db = self.host.raw_database_mut();
        for &(_, file_id) in &removed {
            self.applied_overlay_files.remove(&file_id);
            let root = db.file_source_root(file_id).source_root_id(db);
            write_overlay_text(db, file_id, root, "");
        }

        for overlay in self.session_overlays.values() {
            for file in overlay.files_by_path.values() {
                if self.applied_overlay_files.insert(file.overlay_file) {
                    write_overlay_text(db, file.overlay_file, file.base_source_root, &file.text);
                }
            }
        }
        let ids = self.apply_crate_graph(change);
        for overlay in self.session_overlays.values_mut() {
            // Inserting or removing an earlier overlay can shift this view's source root IDs.
            if !overlay.visible_crates.is_empty() {
                overlay.view.take();
                overlay.visible_crates.clear();
            }
        }
        for ((session, _), builder) in graph.overlays {
            self.session_overlays
                .get_mut(&session)
                .unwrap()
                .visible_crates
                .insert(ids[&builder]);
        }
        Ok(removed
            .into_iter()
            .map(|(key, file_id)| {
                self.free_overlay_files
                    .entry(key)
                    .or_default()
                    .push(file_id);
                file_id
            })
            .collect())
    }

    pub(super) fn recone_session_overlays(&mut self) -> anyhow::Result<()> {
        let overlays = self
            .session_overlays
            .iter()
            .filter(|(_, overlay)| !overlay.open_files.is_empty())
            .map(|(&session_id, overlay)| {
                let files = overlay
                    .open_files
                    .iter()
                    .filter_map(|key| {
                        let file = overlay.files_by_path.get(key)?;
                        Some((
                            file.display_path.clone(),
                            file.text.to_string(),
                            file.line_endings,
                        ))
                    })
                    .collect::<Vec<_>>();
                (session_id, overlay.workspaces.clone(), files)
            })
            .collect::<Vec<_>>();

        for (session_id, workspaces, files) in overlays {
            let files = self.prepare_session_overlay_files(session_id, &workspaces, files)?;
            self.sync_session_overlay(session_id, &workspaces, files, true)?;
        }

        Ok(())
    }

    fn overlay_source_roots(&self) -> anyhow::Result<Vec<SourceRoot>> {
        let db = self.host.raw_database();
        let mut roots = self.applied_source_roots[..self.base_root_count].to_vec();

        for overlay in self.session_overlays.values() {
            let mut files_by_root = BTreeMap::<SourceRootId, FileSet>::new();
            for file in overlay.files_by_path.values() {
                files_by_root
                    .entry(file.base_source_root)
                    .or_default()
                    .insert(file.overlay_file, file.path.clone());
            }

            for (base_source_root, file_set) in files_by_root {
                let base = db.source_root(base_source_root).source_root(db);
                let root = if base.is_library {
                    SourceRoot::new_library(file_set)
                } else {
                    SourceRoot::new_local(file_set)
                };
                roots.push(root);
            }
        }

        Ok(roots)
    }

    fn overlay_crate_graph(&self) -> anyhow::Result<OverlayGraph> {
        let db = self.host.raw_database();
        let mut graph = CrateGraphBuilder::default();
        let mut base_builders = BTreeMap::new();
        for krate in &self.base_crates {
            let data = krate.data(db);
            let extra = krate.extra_data(db);
            let builder = graph.add_crate_root(
                data.root_file_id,
                data.edition,
                extra.display_name.clone(),
                extra.version.clone(),
                krate.cfg_options(db).clone(),
                extra.potential_cfg_options.clone(),
                krate.env(db).clone(),
                data.origin.clone(),
                data.crate_attrs.iter().map(|it| it.to_string()).collect(),
                data.target_kind,
                data.proc_macro_cwd.clone(),
                krate.workspace_data(db).clone(),
            );
            graph.set_proc_macro(builder, data.proc_macro.clone());
            base_builders.insert(*krate, builder);
        }

        let mut overlay_builders = BTreeMap::new();
        for (session_id, overlay) in &self.session_overlays {
            for (base_crate, root_file_id) in &overlay.crates {
                let data = base_crate.data(db);
                let extra = base_crate.extra_data(db);
                let builder = graph.add_crate_root(
                    *root_file_id,
                    data.edition,
                    extra.display_name.clone(),
                    extra.version.clone(),
                    base_crate.cfg_options(db).clone(),
                    extra.potential_cfg_options.clone(),
                    base_crate.env(db).clone(),
                    data.origin.clone(),
                    data.crate_attrs.iter().map(|it| it.to_string()).collect(),
                    data.target_kind,
                    data.proc_macro_cwd.clone(),
                    base_crate.workspace_data(db).clone(),
                );
                graph.set_proc_macro(builder, data.proc_macro.clone());
                overlay_builders.insert((*session_id, *base_crate), builder);
            }
        }

        for krate in &self.base_crates {
            let Some(from) = base_builders.get(krate).copied() else {
                continue;
            };
            for dependency in &krate.data(db).dependencies {
                if let Some(to) = base_builders.get(&dependency.crate_id).copied() {
                    graph
                        .add_dep(
                            from,
                            DependencyBuilder::with_prelude(
                                dependency.name.clone(),
                                to,
                                dependency.is_prelude(),
                                dependency.is_sysroot(),
                            ),
                        )
                        .map_err(|error| anyhow::format_err!("{error:?}"))?;
                }
            }
        }

        for ((session_id, base_crate), from) in &overlay_builders {
            for dependency in &base_crate.data(db).dependencies {
                let to = overlay_builders
                    .get(&(*session_id, dependency.crate_id))
                    .or_else(|| base_builders.get(&dependency.crate_id))
                    .copied();
                if let Some(to) = to {
                    graph
                        .add_dep(
                            *from,
                            DependencyBuilder::with_prelude(
                                dependency.name.clone(),
                                to,
                                dependency.is_prelude(),
                                dependency.is_sysroot(),
                            ),
                        )
                        .map_err(|error| anyhow::format_err!("{error:?}"))?;
                }
            }
        }

        graph.shrink_to_fit();
        let proc_macros = ProcMacrosBuilder::remap(
            db,
            base_builders.into_iter().chain(
                overlay_builders
                    .iter()
                    .map(|(&(_, base), &builder)| (base, builder)),
            ),
        );
        Ok(OverlayGraph {
            graph,
            proc_macros,
            overlays: overlay_builders,
        })
    }

    fn allocate_overlay_file_id(&mut self, key: &str) -> FileId {
        // Inlay hint resolve data can outlive an overlay and refers to the file by its raw ID.
        self.free_overlay_files
            .get_mut(key)
            .and_then(Vec::pop)
            .unwrap_or_else(allocate_shared_file_id)
    }
}
