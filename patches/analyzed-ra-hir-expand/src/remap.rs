use super::{Crate, CrateBuilderId, ProcMacros, ProcMacrosBuilder, SourceDatabase};

impl ProcMacrosBuilder {
    pub fn remap(
        db: &dyn SourceDatabase,
        crates: impl IntoIterator<Item = (Crate, CrateBuilderId)>,
    ) -> Self {
        let loaded = ProcMacros::get(db).by_crate(db);
        Self(
            crates
                .into_iter()
                .filter_map(|(krate, builder)| Some((builder, loaded.get(&krate)?.clone())))
                .collect(),
        )
    }
}
