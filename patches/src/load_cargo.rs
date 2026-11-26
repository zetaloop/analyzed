use r#override::{Source, Sources, item, root};

use std::error::Error;

pub(super) fn patch(sources: &mut Sources) -> Result<(), Box<dyn Error>> {
    sources.edit("src/lib.rs", patch_load_cargo_source)?;
    Ok(())
}

fn patch_load_cargo_source(source: &mut Source) -> Result<(), Box<dyn Error>> {
    for path in [
        "ide_db::base_db::CrateBuilderId",
        "ide_db::base_db::ProcMacroPaths",
        "vfs::file_set::FileSet",
    ] {
        source.select(root())?.add_use(&format!("use {path};"))?;
    }
    source
        .select(root())?
        .mount_module("mod workspace_load", "workspace_load.rs")?;
    for name in [
        "ProcMacroLoad",
        "ProcMacroLoadState",
        "WorkspaceLoad",
        "collect_proc_macros",
        "load_workspace_change",
        "source_root_for_path",
        "source_roots_for_files",
        "workspace_source_root_config",
    ] {
        source
            .select(root())?
            .add_use(&format!("pub use workspace_load::{name};"))?;
    }
    source
        .select(root())?
        .add_use("use workspace_load::load_crate_graph_into_db;")?;
    source
        .select(item("load_crate_graph_into_db"))?
        .rename("_load_crate_graph_into_db")?;
    source
        .select(item("_load_crate_graph_into_db"))?
        .add_attribute("#[allow(dead_code)]")?;
    Ok(())
}
