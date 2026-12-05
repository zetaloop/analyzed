use r#override::{Source, Sources, item, root};

use std::error::Error;

pub(super) fn patch(sources: &mut Sources) -> Result<(), Box<dyn Error>> {
    sources.edit("src/lib.rs", patch_ide_db_source)?;
    sources.edit("src/search.rs", patch_search_source)?;
    sources.edit("src/symbol_index.rs", patch_symbol_index_source)?;
    Ok(())
}

fn patch_ide_db_source(source: &mut Source) -> Result<(), Box<dyn Error>> {
    source
        .select(root())?
        .mount_module("mod visibility", "visibility.rs")?;
    source
        .select(item("RootDatabase"))?
        .add_field("visible_files: Option<std::sync::Arc<rustc_hash::FxHashSet<vfs::FileId>>>")?;
    source
        .select(item("RootDatabase::clone").record("Self"))?
        .add_field("visible_files: self.visible_files.clone()")?;
    source
        .select(item("RootDatabase::new").record("RootDatabase"))?
        .add_field("visible_files: None")?;
    source.select(root())?.mount_module("pub mod gc", "gc.rs")?;
    source
        .select(item("RootDatabase"))?
        .add_field("activity: Option<std::sync::Arc<gc::Activity>>")?;
    source
        .select(item("RootDatabase::clone").record("Self"))?
        .add_field("activity: self.activity.clone()")?;
    source
        .select(item("RootDatabase::new").record("RootDatabase"))?
        .add_field("activity")?;
    source
        .select(item("RootDatabase::new"))?
        .add_parameter("activity: Option<std::sync::Arc<gc::Activity>>")?;
    source
        .select(item("RootDatabase::new"))?
        .rename("with_activity")?;
    source
        .select(item("RootDatabase::with_activity"))?
        .set_visibility("pub(crate)")?;
    Ok(())
}

fn patch_search_source(source: &mut Source) -> Result<(), Box<dyn Error>> {
    source
        .select(root().import("all_crates"))?
        .redirect("crate::visibility::all_crates")?;
    source
        .select(root())?
        .add_use("use crate::visibility::CrateVisibility;")?;
    source
        .select(item("reverse_dependencies").call("transitive_reverse_dependencies"))?
        .redirect("visible_reverse_dependencies")?;
    Ok(())
}

fn patch_symbol_index_source(source: &mut Source) -> Result<(), Box<dyn Error>> {
    source
        .select(item("resolve_path_to_modules").parameter("db"))?
        .set_type("&RootDatabase")?;
    source
        .select(item("world_symbols").call("source_root_crates"))?
        .redirect("crate::visibility::source_root_crates")?;
    source
        .select(item("resolve_path_to_modules").call("Crate::all"))?
        .redirect("crate::visibility::all_hir_crates")?;
    source
        .select(item("resolve_path_to_modules").call("source_root_crates"))?
        .redirect("crate::visibility::source_root_crates")?;
    source
        .select(item("world_symbols").call("search").argument("cb"))?
        .wrap("crate::visibility::visible_symbols(db, _)")?;
    Ok(())
}
