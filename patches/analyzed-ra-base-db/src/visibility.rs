use std::sync::Arc;

use rustc_hash::{FxHashMap, FxHashSet};

use crate::{Crate, SourceDatabase, SourceRootId, raw_all_crates, raw_source_root_crates};

#[derive(Debug, Default)]
pub struct CrateView {
    pub crates: Arc<[Crate]>,
    by_root: FxHashMap<SourceRootId, Vec<Crate>>,
}

impl CrateView {
    pub fn new(db: &dyn SourceDatabase, visible: &FxHashSet<Crate>) -> Self {
        let crates: Arc<[Crate]> = raw_all_crates(db)
            .iter()
            .copied()
            .filter(|id| visible.contains(id))
            .collect();
        let mut by_root = FxHashMap::<_, Vec<_>>::default();
        for &krate in &*crates {
            let root = db
                .file_source_root(krate.data(db).root_file_id)
                .source_root_id(db);
            by_root.entry(root).or_default().push(krate);
        }
        Self { crates, by_root }
    }
}

pub trait CrateVisibility {
    fn crate_view(&self) -> Option<&CrateView> {
        None
    }
}

pub fn all_crates(db: &dyn SourceDatabase) -> Arc<[Crate]> {
    db.crate_view()
        .map_or_else(|| raw_all_crates(db), |view| view.crates.clone())
}

pub fn source_root_crates(db: &dyn SourceDatabase, root: SourceRootId) -> &[Crate] {
    match db.crate_view() {
        Some(view) => view.by_root.get(&root).map_or(&[], Vec::as_slice),
        None => raw_source_root_crates(db, root),
    }
}
