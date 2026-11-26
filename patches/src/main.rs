use std::{env, fs, io, path::Path, process::Command};

use r#override::{Manifest, Package, Result};
use toml::Value;

mod ide;
mod ide_db;
mod load_cargo;
mod ra;

fn main() -> Result<()> {
    let patches = Path::new(env!("CARGO_MANIFEST_DIR"));
    let out = patches.join("target/out");
    let project: Manifest = toml::from_str(include_str!("../../Cargo.toml"))?;
    let version = project["workspace"]["package"]["version"].as_str().unwrap();
    let root = Package::load(env!("CARGO_MANIFEST_PATH"))?.dependency("ra_ap_rust-analyzer")?;
    let ide = root.dependency("ide")?;
    let packages = [
        ("analyzed-ra-ide-db", ide.dependency("ide-db")?),
        ("analyzed-ra-ide-assists", ide.dependency("ide-assists")?),
        (
            "analyzed-ra-ide-completion",
            ide.dependency("ide-completion")?,
        ),
        (
            "analyzed-ra-ide-diagnostics",
            ide.dependency("ide-diagnostics")?,
        ),
        ("analyzed-ra-ide-ssr", ide.dependency("ide-ssr")?),
        ("analyzed-ra-ide", ide),
        ("analyzed-ra-load-cargo", root.dependency("load-cargo")?),
        ("analyzed-ra", root),
    ];
    for (name, package) in &packages {
        let mut sources = package.prepare(out.join(name))?;
        match *name {
            "analyzed-ra" => ra::patch(&mut sources)?,
            "analyzed-ra-ide" => ide::patch(&mut sources)?,
            "analyzed-ra-ide-db" => ide_db::patch(&mut sources)?,
            "analyzed-ra-load-cargo" => load_cargo::patch(&mut sources)?,
            _ => {}
        }
        let overlay = patches.join(name);
        if overlay.is_dir() {
            add_files(&overlay, sources.directory())?;
        }
        let parity = matches!(
            *name,
            "analyzed-ra" | "analyzed-ra-ide" | "analyzed-ra-ide-db"
        );
        sources.manifest(|manifest| {
            let info = manifest["package"].as_table_mut().unwrap();
            info.remove("resolver");
            info.insert("name".into(), (*name).into());
            info.insert("version".into(), version.into());
            info.insert(
                "repository".into(),
                project["workspace"]["package"]["repository"].clone(),
            );
            info.insert(
                "description".into(),
                format!("The analyzed build of {}", package.data().name).into(),
            );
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
            let dependencies = manifest["dependencies"].as_table_mut().unwrap();
            for (alias, dep) in dependencies {
                let upstream = dep.get("package").and_then(Value::as_str).unwrap_or(alias);
                if let Some((replacement, _)) = packages
                    .iter()
                    .find(|(_, p)| p.data().name.as_str() == upstream)
                {
                    let dep = dep
                        .as_table_mut()
                        .ok_or("expected normalized Cargo dependency")?;
                    dep.insert("package".into(), (*replacement).into());
                    dep.insert("version".into(), format!("={version}").into());
                    dep.insert("path".into(), format!("../{replacement}").into());
                }
            }
            if *name != "analyzed-ra-load-cargo" {
                let mut dev = toml::toml! { expect-test = "1.5.1" };
                if *name != "analyzed-ra-ide-db" {
                    for (alias, package_name) in [
                        ("test-fixture", "ra_ap_test_fixture"),
                        ("test-utils", "ra_ap_test_utils"),
                    ] {
                        dev.insert(
                            alias.into(),
                            toml::toml! {
                                package = (package_name)
                                version = (format!("={}", package.data().version))
                            }
                            .into(),
                        );
                    }
                }
                manifest.insert("dev-dependencies".into(), dev.into());
            }
            if *name == "analyzed-ra" {
                manifest["package"]["build"] = false.into();
                manifest.remove("bin");
                manifest["test"][0]["name"] = "lsp_parity".into();
            }
            Ok(())
        })?;
        for file in ["LICENSE-APACHE", "LICENSE-MIT"] {
            if !sources.path(file)?.exists() {
                fs::copy(patches.join("..").join(file), sources.path(file)?)?;
            }
        }
    }
    let mut workspace = toml::toml! {
        [workspace]
        members = (packages.map(|(name, _)| name).to_vec())
        resolver = "3"
    };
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
