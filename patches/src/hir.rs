use r#override::{PackageDir, Result, item, root};

pub(super) fn def(sources: &mut PackageDir) -> Result<()> {
    sources.edit("src/nameres/collector.rs", |source| {
        source.select(item("export_proc_macro").call("enabled"))?.wrap("self.def_map.krate.data(self.db).proc_macro.as_deref().and_then(|library| library.as_ref().ok()).map_or_else(|| _, |library| library.attributes)")
    })?;
    test_db(sources)
}

pub(super) fn test_db(sources: &mut PackageDir) -> Result<()> {
    sources.edit("src/test_db.rs", |source| {
        source
            .select(root())?
            .mount_module("mod visibility", "test_visibility.rs")
    })
}

pub(super) fn expand(sources: &mut PackageDir) -> Result<()> {
    sources.edit("src/change.rs", |source| {
        let apply = item("ChangeWithProcMacros::apply");
        source
            .select(apply.clone())?
            .set_return_type("Option<base_db::CratesIdMap>")?;
        source.select(apply.if_expr())?.wrap("{ _; crates_id_map }")
    })?;
    sources.edit("src/proc_macro.rs", |source| {
        source.select(root())?.mount_module("mod remap", "remap.rs")
    })
}
