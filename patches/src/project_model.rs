use r#override::{Result, Sources, item, root};

pub(super) fn patch(sources: &mut Sources) -> Result<()> {
    sources.edit("src/lib.rs", |source| {
        source
            .select(root())?
            .mount_module("mod tools", "tools.rs")?;
        source.select(root())?.add_use("pub use tools::tool_path;")
    })?;
    sources.edit("src/sysroot.rs", |source| {
        for method in ["prefer_proxy", "path"] {
            source
                .select(item("Sysroot::tool").call(method))?
                .forward("crate::tool_path", &["envs"])?;
        }
        source
            .select(item("discover_sysroot_dir").call("path"))?
            .forward("crate::tool_path", &["extra_env"])
    })?;
    sources.edit("src/cargo_workspace.rs", |source| {
        source
            .select(item("CargoWorkspace"))?
            .add_field("pub(crate) version: Option<semver::Version>")?;
        source
            .select(item("CargoWorkspace::new").record("CargoWorkspace"))?
            .add_field("version: None")
    })?;
    sources.edit("src/toolchain_info/target_tuple.rs", |source| {
        source
            .select(root())?
            .mount_module("mod compiler", "compiler.rs")?;
        source.select(root())?.add_use("pub use compiler::get;")?;
        source
            .select(root())?
            .add_use("pub(crate) use compiler::cargo_targets;")?;
        let host = item("rustc_discover_host_tuple");
        let output = "release: &mut Option<semver::Version>";
        source.select(host.clone())?.add_parameter(output)?;
        source
            .select(host.call("utf8_stdout"))?
            .wrap("_.inspect(|s| *release = compiler::release(s))")?;
        source.select(item("get"))?.set_visibility("")?;
        source.select(item("get"))?.add_parameter(output)?;
        source
            .select(item("get").call("rustc_discover_host_tuple"))?
            .add_argument("release")?;
        source.select(item("get"))?.rename("_get")
    })?;
    sources.edit("src/workspace.rs", |source| {
        source
            .select(root())?
            .mount_module("mod versions", "versions.rs")?;
        for (name, binding) in [
            ("ProjectWorkspace::load_cargo", "cargo"),
            ("ProjectWorkspace::load_detached_file", "cargo_script"),
        ] {
            let load = item(name);
            source
                .select(load.clone().binding("targets"))?
                .set_binding("(targets, rustc_version)")?;
            source
                .select(load.clone().call("target_tuple::get"))?
                .redirect("target_tuple::cargo_targets")?;
            source
                .select(
                    load.clone()
                        .binding(binding)
                        .value()
                        .call("CargoWorkspace::new"),
                )?
                .wrap("_.with_version(toolchain)")?;
            source
                .select(load.record("ProjectWorkspace").field("toolchain"))?
                .set_value("rustc_version")?;
        }
        source
            .select(
                item("ProjectWorkspace::load_inline")
                    .call("sysroot_metadata_config")
                    .argument("toolchain_version"),
            )?
            .set_value("versions::sysroot_cargo(&sysroot, config)")?;
        source
            .select(
                item("ProjectWorkspace::run_build_scripts")
                    .call("run_for_workspace")
                    .call("as_ref"),
            )?
            .set_value("cargo.version.as_ref()")
    })
}
