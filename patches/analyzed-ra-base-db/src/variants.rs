use std::{
    hash::{BuildHasherDefault, Hash, Hasher},
    panic::RefUnwindSafe,
    sync::Weak,
};

use dashmap::DashMap;
use rustc_hash::{FxHashSet, FxHasher};
use smallvec::SmallVec;
use triomphe::Arc;
use vfs::AbsPathBuf;

use super::{
    BuiltCrateData, Crate, CrateBuilder, CrateBuilderId, CrateGraphBuilder, FileId, FxIndexSet,
    ProcMacroLoadingError, SourceDatabase,
};

pub(super) type ProcMacroArtifact = Arc<Result<ProcMacroLibrary, ProcMacroLoadingError>>;

#[derive(Debug, PartialEq, Eq, Hash)]
pub struct ProcMacroLibrary {
    pub path: AbsPathBuf,
    pub attributes: bool,
    pub disabled: Box<[Box<str>]>,
    pub server: ProcMacroServer,
}

// Crate inputs can outlive the last session using a particular worker pool.
#[derive(Debug)]
pub struct ProcMacroServer(Weak<dyn Send + Sync + RefUnwindSafe>);

impl ProcMacroServer {
    pub fn new<T: Send + Sync + RefUnwindSafe + 'static>(client: &std::sync::Arc<T>) -> Self {
        Self(std::sync::Arc::downgrade(client) as Weak<T>)
    }
}

impl PartialEq for ProcMacroServer {
    fn eq(&self, other: &Self) -> bool {
        self.0.ptr_eq(&other.0)
    }
}
impl Eq for ProcMacroServer {}
impl Hash for ProcMacroServer {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.as_ptr().cast::<()>().hash(state);
    }
}

#[derive(Debug, Default)]
pub struct CratesMap(
    pub(super) DashMap<FileId, SmallVec<[Crate; 1]>, BuildHasherDefault<FxHasher>>,
);

pub(super) enum Slot {
    Exact(Crate),
    Update(Crate),
    New,
}

impl CrateGraphBuilder {
    pub fn set_proc_macro(&mut self, id: CrateBuilderId, artifact: Option<ProcMacroArtifact>) {
        self.arena[id].basic.proc_macro = artifact;
    }

    pub(super) fn duplicate_roots(&self) -> FxHashSet<FileId> {
        let mut seen = FxHashSet::default();
        self.iter()
            .map(|id| self[id].basic.root_file_id)
            .filter(|&root| !seen.insert(root))
            .collect()
    }
}

impl CrateBuilder {
    pub(super) fn slot(
        &self,
        db: &dyn SourceDatabase,
        data: &BuiltCrateData,
        candidates: &[Crate],
        shared_root: bool,
        assigned: &FxIndexSet<Crate>,
    ) -> Slot {
        match candidates {
            [] => return Slot::New,
            [only] if !shared_root => return Slot::Update(*only),
            _ => {}
        }
        for &krate in candidates {
            if krate.data(db) == data
                && krate.extra_data(db) == &self.extra
                && krate.cfg_options(db) == &self.cfg_options
                && krate.env(db) == &self.env
                && krate.workspace_data(db) == &self.ws_data
            {
                return Slot::Exact(krate);
            }
        }
        if !shared_root {
            return Slot::Update(candidates[0]);
        }
        // A later builder may still match a live variant from the previous graph.
        let previous = crate::raw_all_crates(db);
        for &krate in candidates {
            if assigned.contains(&krate) {
                continue;
            }
            let retired = matches!(krate.data(db).proc_macro.as_deref(),
                Some(Ok(library)) if library.server.0.strong_count() == 0);
            if retired || !previous.contains(&krate) {
                return Slot::Update(krate);
            }
        }
        Slot::New
    }
}
