use r#override::{PackageDir, Result, item, root};

pub(super) fn patch(sources: &mut PackageDir) -> Result<()> {
    sources.edit("src/lib.rs", |source| {
        source.select(root().import("Command"))?.remove()?;
        source
            .select(root())?
            .mount_module("mod environment", "environment.rs")?;
        source
            .select(root())?
            .add_use("pub use environment::{Command, Environment};")?;
        source.select(root())?.mount_module("mod tools", "tools.rs")
    })?;
    sources.edit("src/sysroot.rs", |source| {
        source
            .select(item("Sysroot").field("root"))?
            .set_visibility("pub(crate)")?;
        let env = "environment: &crate::Environment";
        for (name, ty, init) in [
            (
                "environment",
                "crate::Environment",
                "crate::Environment::INHERIT",
            ),
            ("cargo", "Option<Utf8PathBuf>", "None"),
        ] {
            source
                .select(item("Sysroot"))?
                .add_field(&format!("pub(crate) {name}: {ty}"))?;
            for method in ["empty", "assemble"] {
                source
                    .select(item(&format!("Sysroot::{method}")).record("Sysroot"))?
                    .add_field(&format!("{name}: {init}"))?;
            }
            source
                .select(item("Sysroot::load_workspace").pattern("Self"))?
                .add_field(&format!("{name}: _"))?;
        }
        for method in ["prefer_proxy", "path"] {
            source
                .select(item("Sysroot::tool").call(method))?
                .forward("Self::program", &["self", "envs"])?;
        }
        for method in ["Sysroot::tool", "Sysroot::set_workspace"] {
            source
                .select(item(method).call("var_os"))?
                .forward("crate::Environment::var_os", &["&self.environment"])?;
        }
        source
            .select(item("Sysroot::tool").call("contains_key"))?
            .forward("crate::Environment::contains_key", &[])?;
        source.select(root().import("env"))?.remove()?;
        source
            .select(item("Sysroot::tool"))?
            .set_visibility("pub(crate)")?;
        source
            .select(item("Sysroot::tool"))?
            .rename("tool_command")?;
        source.select(item("Sysroot::tool_path"))?.remove()?;
        source.select(root().import("Env"))?.remove()?;
        for method in ["Sysroot::discover", "Sysroot::discover_with_src_override"] {
            source.select(item(method))?.add_parameter(env)?;
            source
                .select(item(method).call("discover_sysroot_dir"))?
                .add_argument("environment")?;
        }
        let find = "discover_rust_lib_src_dir_or_add_component";
        source
            .select(item("Sysroot::discover").call(find))?
            .add_argument("environment")?;
        source
            .select(item("Sysroot::discover"))?
            .rename("discover_in")?;
        for (owner, method) in [("discover_sysroot_dir", "path"), (find, "prefer_proxy")] {
            source.select(item(owner))?.add_parameter(env)?;
            source.select(item(owner).call(method))?.forward(
                "crate::Environment::tool_path",
                &["environment", "extra_env"],
            )?;
            source
                .select(item(owner).call("toolchain::command"))?
                .wrap("environment.command(_)")?;
        }
        source
            .select(item("Sysroot::discover_rust_lib_src_dir"))?
            .add_parameter(env)?;
        source
            .select(item("Sysroot::discover_rust_lib_src_dir").call("discover_rust_lib_src_dir"))?
            .add_argument("environment")?;
        source
            .select(item(find).call("discover_rust_lib_src_dir"))?
            .add_argument("environment")?;
        source
            .select(item("discover_rust_lib_src_dir").has(root().parameter("sysroot_path")))?
            .add_parameter(env)?;
        source
            .select(
                item("discover_rust_lib_src_dir")
                    .has(root().parameter("sysroot_path"))
                    .call("env::var"),
            )?
            .forward(
                "crate::Environment::var",
                &["environment", "&Default::default()"],
            )
    })?;
    sources.edit("src/cargo_workspace.rs", |source| {
        source.select(item("CargoConfig"))?.add_field("pub environment: crate::Environment")?;
        source.select(item("FetchMetadata").field("command"))?.set_type("crate::Command<cargo_metadata::MetadataCommand>")?;
        let new=item("FetchMetadata::new");
        source.select(new.clone().call("MetadataCommand::new"))?.wrap("crate::Command(_)")?;
        source.select(new.call("for_each").closure().body())?.set_value("{ match val { Some(val) => command.env(var, val), None => command.env_remove(var) }; }")?;
        source.select(item("FetchMetadata::exec").call("spawn_with_streaming_output").call("cargo_command"))?.wrap("_.0")?;
        source.select(item("CargoWorkspace"))?.add_field("pub(crate) version: Option<semver::Version>")?;
        source.select(item("CargoWorkspace::new").record("CargoWorkspace"))?.add_field("version: None")?;
        source.select(item("CargoWorkspace"))?.add_field("pub(crate) cargo_path: Utf8PathBuf")?;
        source.select(item("CargoWorkspace::new").record("CargoWorkspace"))?.add_field("cargo_path: Tool::Cargo.name().into()")
    })?;
    sources.edit("src/build_dependencies.rs", |source| {
        source
            .select(root().import("Command"))?
            .redirect("crate::Command")?;
        source
            .select(item("WorkspaceBuildScripts::build_command").call("toolchain::command"))?
            .wrap("config.environment.command(_)")?;
        source
            .select(
                item("WorkspaceBuildScripts::run_command")
                    .call("stdx::process::spawn_with_streaming_output")
                    .argument("cmd"),
            )?
            .wrap("_.0")
    })?;
    sources.edit("src/env.rs", |source| {
        let function = item("cargo_config_env");
        source
            .select(function.clone())?
            .add_parameter("environment: &crate::Environment")?;
        for kind in ["DeValue::String", "DeValue::Table"] {
            source
                .select(function.clone().arm(kind).call("std::env::var"))?
                .forward("crate::Environment::var", &["environment", "extra_env"])?;
        }
        for test in [
            "parse_output_cargo_config_env_works",
            "cargo_config_env_respects_process_env",
        ] {
            source
                .select(item(test).call("cargo_config_env"))?
                .add_argument("&crate::Environment::INHERIT")?;
        }
        Ok(())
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
        // cargo_config_env already merges the editor overrides with Cargo's [env] table.
        let load = item("ProjectWorkspace::load_cargo");
        let extra = root().for_loop().has(root().references("config.extra_env"));
        source
            .select(
                load.clone()
                    .body()
                    .region(extra.clone().before(), extra.after()),
            )?
            .remove()?;
        source
            .select(
                load.body()
                    .region(root().binding("join").after(), root().end())
                    .binding("cargo_env"),
            )?
            .set_binding("cargo_env")?;
        for name in [
            "ProjectWorkspace::load_cargo",
            "ProjectWorkspace::load_detached_file",
            "ProjectWorkspace::load_inline",
        ] {
            source
                .select(item(name).binding("sysroot").value())?
                .wrap("_.with_environment(config)")?;
        }
        source
            .select(
                item("ProjectWorkspace::load_cargo").call("Sysroot::discover_with_src_override"),
            )?
            .add_argument("&config.environment")?;
        for (name, binding) in [
            ("ProjectWorkspace::load_cargo", "cargo"),
            ("ProjectWorkspace::load_detached_file", "cargo_script"),
        ] {
            let load = item(name);
            source
                .select(load.clone().call("Sysroot::discover"))?
                .add_argument("&config.environment")?;
            source
                .select(load.clone().call("Sysroot::discover"))?
                .redirect("Sysroot::discover_in")?;
            source
                .select(load.clone().call("Sysroot::discover_rust_lib_src_dir"))?
                .add_argument("&config.environment")?;
            source
                .select(load.clone().call("cargo_config_env"))?
                .add_argument("&config.environment")?;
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
                .wrap("_.with_toolchain(toolchain, &sysroot, config)")?;
            source
                .select(load.record("ProjectWorkspace").field("toolchain"))?
                .set_value("rustc_version")?;
        }
        let graph = item("cargo_to_crate_graph");
        for function in ["add_target_crate_root", "handle_rustc_crates"] {
            source
                .select(graph.clone().call(function).argument("cargo_path"))?
                .set_value("&cargo.cargo_path")?;
        }
        let path = root().binding("cargo_path");
        source
            .select(graph.body().region(path.clone().before(), path.after()))?
            .remove()?;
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
