use super::*;

#[derive(Default)]
pub(super) struct WorldRoots {
    config: SourceRootConfig,
    slots: Vec<SourceRootId>,
    prefixes: FxHashMap<Vec<u8>, SourceRootId>,
}

impl WorldRoots {
    pub(super) fn configure(
        &mut self,
        workspaces: &mut Workspaces,
        parents_changed: &mut rustc_hash::FxHashSet<WorkspaceId>,
    ) -> Vec<SourceRoot> {
        self.config = load_cargo::ProjectFolders::from_workspaces(
            workspaces.values().map(|ws| &ws.workspace),
            &[],
            None,
        )
        .source_root_config;
        let prefixes = self.config.fsc.roots();
        let mut slots = vec![None; self.config.fsc.partition(&Vfs::default()).len()];
        // Slot zero is the catch-all. Preserve the IDs of surviving include roots.
        *slots.last_mut().unwrap() = Some(SourceRootId(0));
        let mut used = BTreeSet::from([SourceRootId(0)]);
        for (prefix, index) in &prefixes {
            let slot = &mut slots[*index as usize];
            if slot.is_none()
                && let Some(&id) = self.prefixes.get(prefix)
                && used.insert(id)
            {
                *slot = Some(id);
            }
        }
        let mut free = (1..).map(SourceRootId).filter(|id| !used.contains(id));
        self.slots = slots
            .into_iter()
            .map(|slot| slot.unwrap_or_else(|| free.next().unwrap()))
            .collect();
        self.prefixes = prefixes
            .into_iter()
            .map(|(prefix, index)| (prefix, self.slots[index as usize]))
            .collect();
        let len = self.slots.iter().map(|id| id.0 as usize).max().unwrap() + 1;
        let mut sets = vec![FileSet::default(); len];
        let mut seen = rustc_hash::FxHashSet::default();
        for (index, ws) in workspaces.iter_mut() {
            let local: FxHashMap<_, _> = ws
                .input
                .source_root_config
                .fsc
                .roots()
                .into_iter()
                .filter_map(|(path, index)| {
                    Some((SourceRootId(index as u32), *self.prefixes.get(&path)?))
                })
                .collect();
            let parents = ws
                .input
                .source_root_config
                .source_root_parent_map()
                .into_iter()
                .filter_map(|(kid, parent)| Some((*local.get(&kid)?, *local.get(&parent)?)))
                .collect();
            if ws.source_root_parent_map != parents {
                parents_changed.insert(index.clone());
                ws.source_root_parent_map = parents;
            }
            for (id, path) in ws._vfs.iter() {
                if ws._vfs.exists(id) && seen.insert(id) {
                    sets[self.slot(path).0 as usize].insert(id, path.clone());
                }
            }
        }
        let local: BTreeSet<_> = self
            .config
            .local_filesets
            .iter()
            .map(|&i| self.slots[i as usize])
            .collect();
        sets.into_iter()
            .enumerate()
            .map(|(i, files)| {
                if local.contains(&SourceRootId(i as u32)) {
                    SourceRoot::new_local(files)
                } else {
                    SourceRoot::new_library(files)
                }
            })
            .collect()
    }

    pub(super) fn slot(&self, path: &VfsPath) -> SourceRootId {
        self.config
            .fsc
            .classify_path(path)
            .map_or(SourceRootId(0), |i| self.slots[i])
    }
}
