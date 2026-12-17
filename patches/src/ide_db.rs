use r#override::{PackageDir, Source, item, root};

use std::error::Error;

pub(super) fn patch(sources: &mut PackageDir) -> Result<(), Box<dyn Error>> {
    sources.edit("src/lib.rs", patch_ide_db_source)?;
    sources.edit("src/symbol_index.rs", patch_symbol_index_source)?;
    Ok(())
}

fn patch_ide_db_source(source: &mut Source) -> Result<(), Box<dyn Error>> {
    source
        .select(root())?
        .mount_module("mod visibility", "visibility.rs")?;
    source
        .select(item("RootDatabase"))?
        .add_field("crate_view: Option<std::sync::Arc<base_db::CrateView>>")?;
    source
        .select(item("RootDatabase::clone").record("Self"))?
        .add_field("crate_view: self.crate_view.clone()")?;
    source
        .select(item("RootDatabase::new").record("RootDatabase"))?
        .add_field("crate_view: None")?;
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

fn patch_symbol_index_source(source: &mut Source) -> r#override::Result<()> {
    let world = item("world_symbols");
    for search in ["for_each_with", "map"] {
        source
            .select(
                world
                    .clone()
                    .call(search)
                    .has(root().call("SymbolIndex::library_symbols"))
                    .call("roots"),
            )?
            .set_value("crate::visibility::library_crates(db)")?;
    }
    let library = item("library_symbols").has(root().call("InternedSourceRootId::new"));
    let tracked = item("library_symbols::library_symbols");
    source
        .select(tracked.clone().call("flat_map"))?
        .set_value("Crate::from(krate).modules(db).into_iter()")?;

    for f in [library, tracked] {
        source
            .select(f.clone().parameter("source_root_id"))?
            .set_type("base_db::Crate")?;
        source
            .select(f.parameter("source_root_id"))?
            .set_binding("krate")?;
    }
    source
        .select(root().call("InternedSourceRootId::new"))?
        .set_value("krate")?;
    for name in ["InternedSourceRootId", "SourceRootId", "LibraryRoots"] {
        source.select(root().import(name))?.remove()?;
    }
    let prelude = item("extern_prelude_symbols::extern_prelude_symbols");
    source
        .select(prelude.clone())?
        .add_parameter("crates: crate::visibility::InternedCrates<'db>")?;
    source
        .select(prelude.call("Crate::all"))?
        .set_value("crates.crates(db).iter().copied().map(Crate::from)")?;
    source
        .select(item("extern_prelude_symbols").call("extern_prelude_symbols"))?
        .add_argument("crate::visibility::InternedCrates::new(db, base_db::all_crates(db))")?;
    Ok(())
}
