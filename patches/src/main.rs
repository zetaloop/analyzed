use std::{collections::BTreeMap, env, fs, io, path::Path, process::Command};

use r#override::{Manifest, Package, PackageDir, Result, Workspace};

mod base_db;
mod hir;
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
    let hir = root.dependency("hir")?;
    let ide_db = root.dependency("ide-db")?;
    let model = root.dependency("project-model")?;

    let mut edits = BTreeMap::new();
    let mut patch = |package: Package, edit: fn(&mut PackageDir) -> Result<()>| {
        edits.insert(package.data().id.clone(), edit);
        package
    };
    let dependencies = [
        patch(hir.dependency("base-db")?, base_db::patch),
        patch(hir.dependency("hir-def")?, hir::def),
        patch(hir.dependency("hir-expand")?, hir::expand),
        patch(hir.dependency("hir-ide")?, hir::test_db),
        patch(root.dependency("ide")?, ide::patch),
        patch(ide_db.clone(), ide_db::patch),
        patch(root.dependency("load-cargo")?, load_cargo::patch),
        patch(root.dependency("proc-macro-api")?, proc_macro_api::patch),
        patch(model.clone(), project_model::patch),
        patch(root.dependency("vfs-notify")?, notify::patch),
    ];
    let workspace = Workspace::derive(
        &[patch(root, ra::patch)],
        &dependencies,
        version,
        package_name,
    )?;
    let tests = test_dependencies(&workspace, &ide_db)?;
    let model = workspace
        .dependency(&model)
        .ok_or("missing project model")?;
    let mut hir_tests = tests.clone();
    hir_tests.insert("project-model".into(), model.into());
    let edit_member = |name: &str, sources: &mut PackageDir| -> Result<()> {
        if let Some(edit) = edits.get(&sources.package().data().id) {
            edit(sources)?;
        }
        let package = sources.package().clone();
        let overlay = patches.join(name);
        if overlay.is_dir() {
            add_files(&overlay, sources.directory())?;
        }
        let parity = matches!(
            name,
            "analyzed-ra" | "analyzed-ra-ide" | "analyzed-ra-ide-db"
        );
        sources.manifest(|manifest| {
            let info = table(manifest, "package");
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
                vec![".override-source", "Cargo.lock"].into(),
            );
            table(manifest, "lib").insert("test".into(), parity.into());
            match name {
                "analyzed-ra-base-db" => {
                    table(manifest, "dependencies").insert("smallvec".into(), "1".into());
                }
                "analyzed-ra-project-model" => {
                    table(manifest, "dependencies").insert("same-file".into(), "1".into());
                }
                "analyzed-ra" => {
                    manifest["package"]["build"] = false.into();
                    manifest.remove("bin");
                    manifest["test"][0]["name"] = "lsp_parity".into();
                }
                _ => {}
            }
            let dev = match name {
                "analyzed-ra-proc-macro-api" => toml::toml! {
                    proc-macro-api = { package = (name), path = ".", features = ["in-ra", "in-proc-macro-srv"] }
                },
                "analyzed-ra-hir-ide" => hir_tests.clone(),
                "analyzed-ra"
                | "analyzed-ra-hir-def"
                | "analyzed-ra-ide"
                | "analyzed-ra-ide-assists"
                | "analyzed-ra-ide-completion"
                | "analyzed-ra-ide-diagnostics"
                | "analyzed-ra-ide-ssr" => tests.clone(),
                _ => return Ok(()),
            };
            table(manifest, "dev-dependencies").extend(dev);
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
    };
    workspace.patch(out, |dir| {
        for (name, sources) in dir.members() {
            edit_member(name, sources)?;
        }
        dir.manifest(|manifest| {
            manifest.insert("profile".into(), project["profile"].clone());
            Ok(())
        })?;
        fs::copy(
            patches.join("workspace/clippy.toml"),
            dir.path("clippy.toml")?,
        )?;
        fs::create_dir_all(dir.path(".cargo")?)?;
        fs::write(
            dir.path(".cargo/config.toml")?,
            "[env]\nCARGO_WORKSPACE_DIR = { value = \".\", relative = true }\n",
        )?;
        fs::copy(dir.path("analyzed-ra/Cargo.lock")?, dir.path("Cargo.lock")?)?;
        if !Command::new(env::var_os("CARGO").unwrap_or_else(|| "cargo".into()))
            .args(["update", "--workspace"])
            .current_dir(dir.directory())
            .status()?
            .success()
        {
            return Err("could not resolve the patched workspace".into());
        }
        Ok(())
    })
}

fn package_name(package: &Package) -> String {
    match package.data().name.as_str() {
        "ra_ap_rust-analyzer" => "analyzed-ra".into(),
        name => format!(
            "analyzed-ra-{}",
            name.trim_start_matches("ra_ap_").replace('_', "-")
        ),
    }
}

fn table<'a>(manifest: &'a mut Manifest, section: &str) -> &'a mut Manifest {
    manifest
        .entry(section)
        .or_insert_with(|| Manifest::new().into())
        .as_table_mut()
        .unwrap()
}

fn test_dependencies(workspace: &Workspace, ide_db: &Package) -> Result<Manifest> {
    let fixture = workspace
        .dependency(&ide_db.dependency("test-fixture")?)
        .ok_or("missing test fixture")?;
    let utils = ide_db.dependency("test-utils")?;
    let expect = ide_db
        .data()
        .dependencies
        .iter()
        .find(|dep| dep.name == "expect-test")
        .ok_or("missing expect-test")?;
    Ok(toml::toml! {
        expect-test = (expect.req.to_string())
        test-fixture = (fixture)
        test-utils = { package = (utils.data().name.as_str()), version = (format!("={}", utils.data().version)) }
    })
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
