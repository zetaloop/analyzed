use r#override::{Source, Sources, item, root};

use std::error::Error;

pub(super) fn patch(sources: &mut Sources) -> Result<(), Box<dyn Error>> {
    sources.edit("src/lib.rs", patch_load_cargo_source)?;
    Ok(())
}

fn patch_load_cargo_source(source: &mut Source) -> Result<(), Box<dyn Error>> {
    source.select(root().import("ProcMacroKind"))?.remove()?;
    source
        .select(root())?
        .add_use("pub use hir_expand::proc_macro::ProcMacroKind;")?;
    let folders = item("ProjectFolders::new");
    for binding in ["roots", "uncovered_ws_roots"] {
        source
            .select(
                folders
                    .clone()
                    .binding(binding)
                    .value()
                    .call("iter")
                    .references("workspaces"),
            )?
            .set_value("workspaces.clone()")?;
    }
    source
        .select(
            folders
                .clone()
                .for_loop()
                .condition()
                .call("iter")
                .references("workspaces"),
        )?
        .set_value("workspaces")?;
    source.select(folders)?.set_signature(
        "pub fn from_workspaces<'a>(workspaces: impl Iterator<Item = &'a ProjectWorkspace> + Clone, global_excludes: &[AbsPathBuf], user_config_dir_path: Option<&AbsPath>) -> ProjectFolders",
    )?;
    for path in [
        "ide_db::base_db::CrateBuilderId",
        "ide_db::base_db::ProcMacroPaths",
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
    source.select(load.body().region(
        root().call("enable_proc_attr_macros").after(),
        root().binding("source_roots").before(),
    ))?.extract(
        "fn load_files(vfs: &mut vfs::Vfs, receiver: &Receiver<vfs::loader::Message>, mut file_text: impl FnMut(&vfs::Vfs, FileId, Option<String>))",
        &["vfs", "receiver", "|_, file_id, text| analysis_change.change_file(file_id, text)"],
    )?;
    Ok(())
}
