use std::{ops::ControlFlow, sync::Arc};

use base_db::{Crate, CrateView, CrateVisibility, LibraryRoots, SourceDatabase};
use hir::{ModuleDef, symbols::FileSymbol};

use crate::RootDatabase;

impl CrateVisibility for RootDatabase {
    fn crate_view(&self) -> Option<&CrateView> {
        self.crate_view.as_deref()
    }
}

impl RootDatabase {
    pub fn crate_revision(&self, krate: Crate) -> salsa::Revision {
        #[salsa::tracked(returns(copy))]
        fn revision(db: &dyn SourceDatabase, krate: Crate) -> salsa::Revision {
            let data = krate.data(db);
            let root = db.file_source_root(data.root_file_id).source_root_id(db);
            _ = (
                db.source_root(root).source_root(db),
                krate.cfg_options(db),
                krate.env(db),
                krate.workspace_data(db),
                krate.extra_data(db),
                hir::ProcMacros::get_for_crate(db, krate),
            );
            db.nonce_and_revision().1
        }
        revision(self, krate)
    }

    pub fn with_crate_view(mut self, view: Arc<CrateView>) -> Self {
        self.crate_view = Some(view);
        self
    }
}

pub(crate) fn library_crates(db: &RootDatabase) -> Vec<Crate> {
    LibraryRoots::get(db)
        .roots(db)
        .iter()
        .flat_map(|&root| base_db::source_root_crates(db, root).iter().copied())
        .collect()
}

pub(crate) fn visible_symbols<'db, T>(
    db: &'db RootDatabase,
    mut callback: impl FnMut(&'db FileSymbol<'db>) -> ControlFlow<T>,
) -> impl FnMut(&'db FileSymbol<'db>) -> ControlFlow<T> {
    move |symbol| {
        if !symbol.is_import
            && let ModuleDef::Module(module) = symbol.def
            && module.is_crate_root(db)
        {
            let krate: Crate = module.krate(db).into();
            let root = db
                .file_source_root(krate.data(db).root_file_id)
                .source_root_id(db);
            if !base_db::source_root_crates(db, root).contains(&krate) {
                return ControlFlow::Continue(());
            }
        }
        callback(symbol)
    }
}
