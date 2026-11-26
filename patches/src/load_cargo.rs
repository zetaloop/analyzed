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
    let load = item("load_crate_graph_into_db");
    source
        .select(load.clone().call("change_file"))?
        .set_value("file_text(vfs, file.file_id, text)")?;
    let files = source
        .select(load.clone().body().region(
            root().call("enable_proc_attr_macros").after(),
            root().binding("source_roots").before(),
        ))?
        .text();
    source
        .select(load.clone().body())?
        .set_value(&format!("{{{files}}}"))?;
    source.select(load)?.set_signature("fn load_files(vfs: &mut vfs::Vfs, receiver: &Receiver<vfs::loader::Message>, mut file_text: impl FnMut(&vfs::Vfs, FileId, String))")?;
    source
        .select(root())?
        .add_use("use workspace_load::load_crate_graph_into_db;")?;
    Ok(())
}
