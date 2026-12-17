use std::{env, fs, io, path::Path, process::Command};

use r#override::{Manifest, Package, Result, Workspace, item};

mod base_db;
mod ide;
mod ide_db;
mod load_cargo;
mod notify;
mod proc_macro_api;
mod project_model;
mod ra;

fn main() -> Result<()> {
    let patches = Path::new(env!("CARGO_MANIFEST_DIR"));
    let out = patches.join("target/out");
    let project: Manifest = toml::from_str(include_str!("../../Cargo.toml"))?;
    let version = project["workspace"]["package"]["version"].as_str().unwrap();
    let root = Package::load(env!("CARGO_MANIFEST_PATH"))?.dependency("ra_ap_rust-analyzer")?;
    let base = root.dependency("hir")?.dependency("base-db")?;
    let proc_api = root.dependency("proc-macro-api")?;
    let notify = root.dependency("vfs-notify")?;
    let model = root.dependency("project-model")?;
    let fixture = root.dependency("ide-db")?.dependency("test-fixture")?;
    let workspace = Workspace::derive(&[root], &[base, proc_api, notify], version, |package| {
        let name = package.data().name.as_str();
        match name {
            "ra_ap_rust-analyzer" => "analyzed-ra".into(),
            name => format!(
                "analyzed-ra-{}",
                name.trim_start_matches("ra_ap_").replace('_', "-")
            ),
        }
    })?;
    let fixture = workspace
        .dependency(&fixture)
        .ok_or("missing test fixture")?;
    let model = workspace
        .dependency(&model)
        .ok_or("missing project model")?;
    workspace.patch(&out, |name, sources| {
        let package = sources.package().clone();
        match name {
            "analyzed-ra-vfs-notify" => notify::patch(sources)?,
            "analyzed-ra-proc-macro-api" => proc_macro_api::patch(sources)?,
            "analyzed-ra-base-db" => base_db::patch(sources)?,
            "analyzed-ra-hir-def" | "analyzed-ra-hir-ide" => {
                if name == "analyzed-ra-hir-def" {
                    sources.edit("src/nameres/collector.rs", |source| {
                        source.select(item("export_proc_macro").call("enabled"))?.wrap("self.def_map.krate.data(self.db).proc_macro.as_deref().and_then(|library| library.as_ref().ok()).map_or_else(|| _, |library| library.attributes)")
                    })?;
                }
                sources.edit("src/test_db.rs", |source| {
                    source
                        .select(r#override::root())?
                        .mount_module("mod visibility", "test_visibility.rs")
                })?
            }
            "analyzed-ra-hir-expand" => {
                sources.edit("src/change.rs", |source| {
                    let apply = item("ChangeWithProcMacros::apply");
                    source
                        .select(apply.clone())?
                        .set_return_type("Option<base_db::CratesIdMap>")?;
                    source.select(apply.if_expr())?.wrap("{ _; crates_id_map }")
                })?;
                sources.edit("src/proc_macro.rs", |source| {
                    source
                        .select(r#override::root())?
                        .mount_module("mod remap", "remap.rs")
                })?;
            }
            "analyzed-ra" => ra::patch(sources)?,
            "analyzed-ra-ide" => ide::patch(sources)?,
            "analyzed-ra-ide-db" => ide_db::patch(sources)?,
            "analyzed-ra-load-cargo" => load_cargo::patch(sources)?,
            "analyzed-ra-project-model" => project_model::patch(sources)?,
            _ => {}
        }
        let overlay = patches.join(name);
        if overlay.is_dir() {
            add_files(&overlay, sources.directory())?;
        }
        let parity = matches!(
            name,
            "analyzed-ra" | "analyzed-ra-ide" | "analyzed-ra-ide-db"
        );
        sources.manifest(|manifest| {
            let info = manifest["package"].as_table_mut().unwrap();
            info.insert(
                "repository".into(),
                project["workspace"]["package"]["repository"].clone(),
            );
            info.insert(
                "description".into(),
                format!("The analyzed build of {}", package.data().name).into(),
            );
            info.insert("readme".into(), "README.md".into());
            info.insert(
                "exclude".into(),
                vec![
                    ".override-source",
                    "Cargo.toml.orig",
                    ".cargo_vcs_info.json",
                    "Cargo.lock",
                ]
                .into(),
            );
            manifest["lib"]
                .as_table_mut()
                .unwrap()
                .insert("test".into(), parity.into());
            if name == "analyzed-ra-base-db" {
                manifest["dependencies"]
                    .as_table_mut()
                    .unwrap()
                    .insert("smallvec".into(), "1".into());
            }
            if name == "analyzed-ra-project-model" {
                manifest["dependencies"]
                    .as_table_mut()
                    .unwrap()
                    .insert("same-file".into(), "1".into());
            }
            if name == "analyzed-ra-proc-macro-api" {
                manifest.insert("dev-dependencies".into(), toml::toml! {
                    proc-macro-api = { package = "analyzed-ra-proc-macro-api", path = ".", features = ["in-ra", "in-proc-macro-srv"] }
                }.into());
            }
            if matches!(
                name,
                "analyzed-ra"
                    | "analyzed-ra-hir-def"
                    | "analyzed-ra-hir-ide"
                    | "analyzed-ra-ide"
                    | "analyzed-ra-ide-assists"
                    | "analyzed-ra-ide-completion"
                    | "analyzed-ra-ide-diagnostics"
                    | "analyzed-ra-ide-ssr"
            ) {
                let upstream = format!("={}", package.data().version);
                let mut dev = toml::toml! {
                    expect-test = "1.5.1"
                    test-fixture = (fixture.clone())
                    test-utils = { package = "ra_ap_test_utils", version = (upstream) }
                };
                if name == "analyzed-ra-hir-ide" {
                    dev.insert("project-model".into(), model.clone().into());
                }
                manifest.insert("dev-dependencies".into(), dev.into());
            }
            if name == "analyzed-ra" {
                manifest["package"]["build"] = false.into();
                manifest.remove("bin");
                manifest["test"][0]["name"] = "lsp_parity".into();
            }
            Ok(())
        })?;
        let upstream = &package.data().name;
        let upstream_version = &package.data().version;
        fs::write(
            sources.path("README.md")?,
            format!(
                "# {name}\n\nPatched build of [`{upstream}`](https://crates.io/crates/{upstream}) `{upstream_version}` for [analyzed](https://github.com/zetaloop/analyzed).\n\nPublished as an internal dependency of `analyzed`; external projects should depend on `{upstream}` directly.\n"
            ),
        )?;
        for file in ["LICENSE-APACHE", "LICENSE-MIT"] {
            if !sources.path(file)?.exists() {
                fs::copy(patches.join("..").join(file), sources.path(file)?)?;
            }
        }
        Ok(())
    })?;
    let mut workspace: Manifest = toml::from_str(&fs::read_to_string(out.join("Cargo.toml"))?)?;
    workspace.insert("profile".into(), project["profile"].clone());
    fs::write(out.join("Cargo.toml"), toml::to_string(&workspace)?)?;
    fs::copy(
        patches.join("workspace/clippy.toml"),
        out.join("clippy.toml"),
    )?;
    fs::create_dir_all(out.join(".cargo"))?;
    fs::write(
        out.join(".cargo/config.toml"),
        "[env]\nCARGO_WORKSPACE_DIR = { value = \".\", relative = true }\n",
    )?;
    fs::copy(out.join("analyzed-ra/Cargo.lock"), out.join("Cargo.lock"))?;
    if !Command::new(env::var_os("CARGO").unwrap_or_else(|| "cargo".into()))
        .args(["update", "--workspace"])
        .current_dir(out)
        .status()?
        .success()
    {
        return Err("could not resolve the patched workspace".into());
    }
    Ok(())
}

fn add_files(from: &Path, to: &Path) -> Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let dest = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            add_files(&entry.path(), &dest)?;
        } else {
            io::copy(
                &mut fs::File::open(entry.path())?,
                &mut fs::File::create_new(dest)?,
            )?;
        }
    }
    Ok(())
}
