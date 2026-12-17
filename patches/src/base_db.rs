use std::error::Error;

use r#override::{PackageDir, Source, item, root};

pub(super) fn patch(sources: &mut PackageDir) -> Result<(), Box<dyn Error>> {
    sources.edit("src/input.rs", patch_input)?;
    sources.edit("src/lib.rs", |source| {
        source.select(root().import("UniqueCrateData"))?.remove()?;
        source
            .select(root())?
            .add_use("pub use input::{ProcMacroLibrary, ProcMacroServer};")?;
        source
            .select(item("SourceDatabase"))?
            .add_bound("CrateVisibility")?;
        source
            .select(item("all_crates"))?
            .rename("raw_all_crates")?;
        source
            .select(item("source_root_crates").has(root().call("InternedSourceRootId::new")))?
            .rename("raw_source_root_crates")?;
        source
            .select(root())?
            .mount_module("mod visibility", "visibility.rs")?;
        source.select(root())?.add_use(
            "pub use visibility::{CrateView, CrateVisibility, all_crates, source_root_crates};",
        )
    })
}

fn patch_input(source: &mut Source) -> Result<(), Box<dyn Error>> {
    source
        .select(item("CrateData"))?
        .add_field("pub proc_macro: Option<variants::ProcMacroArtifact>")?;
    source
        .select(item("CrateGraphBuilder::add_crate_root").record("CrateData"))?
        .add_field("proc_macro: None")?;
    let set = item("CrateGraphBuilder::set_in_db");
    source
        .select(set.clone().call("all_crates"))?
        .redirect("crate::raw_all_crates")?;
    let go = set.clone().item("go");
    source
        .select(go.clone().record("BuiltCrateData"))?
        .add_field("proc_macro: krate.basic.proc_macro.clone()")?;
    source
        .select(
            set.clone()
                .for_loop()
                .call("go")
                .argument("visited_root_files"),
        )?
        .set_value("&duplicate_roots")?;
    source
        .select(go.clone().call("go").argument("visited_root_files"))?
        .set_value("duplicate_roots")?;
    source
        .select(go.clone().parameter("visited_root_files"))?
        .set_type("&FxHashSet<FileId>")?;
    source
        .select(go.clone().parameter("visited_root_files"))?
        .set_binding("duplicate_roots")?;
    source
        .select(set.clone().binding("visited_root_files").value())?
        .set_value("self.duplicate_roots()")?;
    source
        .select(set.clone().binding("visited_root_files"))?
        .set_binding("duplicate_roots")?;
    source
        .select(go.clone().binding("disambiguator").value())?
        .set_value("crates_map.0.entry(crate_data.root_file_id).or_default()")?;
    source
        .select(go.clone().binding("disambiguator"))?
        .set_binding("mut candidates")?;
    source
        .select(go.clone().body().region(
            root().binding("unique_crate_data").before(),
            root().binding("unique_crate_data").after(),
        ))?
        .remove()?;
    let occupied = go.clone().arm("Entry::Occupied");
    source
        .select(
            occupied
                .clone()
                .body()
                .region(root().binding("old_crate").after(), root().end()),
        )?
        .retain()?;
    source
        .select(occupied.pattern("Entry::Occupied"))?
        .set_binding("variants::Slot::Update(old_crate)")?;
    let vacant = go.clone().arm("Entry::Vacant");
    source
        .select(vacant.clone().call("insert"))?
        .set_value("candidates.push(input)")?;
    source
        .select(vacant.pattern("Entry::Vacant"))?
        .set_binding("variants::Slot::New")?;
    source.select(go.clone().binding("crate_input").value().call("entry"))?.set_value("krate.slot(db, &crate_data, &candidates, duplicate_roots.contains(&crate_data.root_file_id), all_crates)")?;
    source
        .select(go.binding("crate_input").value())?
        .add_arm("variants::Slot::Exact(input) => input")?;
    for name in ["UniqueCrateData", "CratesMap"] {
        source.select(item(name))?.remove()?;
    }
    for name in [
        "HashableCfgOptions",
        "Entry",
        "BuildHasherDefault",
        "FxHasher",
        "DashMap",
    ] {
        source.select(root().import(name))?.remove()?;
    }
    source
        .select(root())?
        .mount_module("mod variants", "variants.rs")?;
    source
        .select(root())?
        .add_use("pub use variants::{CratesMap, ProcMacroLibrary, ProcMacroServer};")?;
    Ok(())
}
