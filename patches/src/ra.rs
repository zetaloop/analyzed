use std::{env, error::Error, fmt, fs, path::Path, time::Duration};

use r#override::{PackageDir, Source, arm, item, root};

const RA_REPOSITORY: &str = "rust-lang/rust-analyzer";

pub(super) fn patch(sources: &mut PackageDir) -> Result<(), Box<dyn Error>> {
    restore_rust_analyzer_source(&sources.path("src")?)?;
    let revision = crate_git_revision(sources.directory())?
        .ok_or("ra_ap_rust-analyzer does not contain .cargo_vcs_info.json")?;
    let pinned = pinned_upstream("release")?;
    let pinned_tag = pinned_upstream("tag")?;
    let release = if offline_build() {
        pinned
    } else {
        match rust_analyzer_release(&revision, &pinned_tag) {
            Ok(release) => {
                if release != pinned {
                    return Err(format!(
                        "[package.metadata.upstream] release is {pinned}, but the rust-analyzer \
                         release for commit {revision} is {release}"
                    )
                    .into());
                }
                release
            }
            Err(error) if error.is::<GithubUnavailable>() => {
                eprintln!("could not verify the pinned upstream release {pinned}: {error}");
                pinned
            }
            Err(error) => return Err(error),
        }
    };
    sources.edit("src/command.rs", |source| {
        source
            .select(item("spawn").call("with_context").closure().body())?
            .set_value(r#"format!("Failed to spawn {program:?} {arguments:?}")"#)
    })?;
    sources.edit("src/config.rs", patch_config_source)?;
    sources.edit("src/discover.rs", patch_discover_source)?;
    sources.edit("src/cli/ssr.rs", |source| {
        source.select(item("Ssr::run").body())?.extract(
            "pub fn run_in(self, path: &std::path::Path) -> anyhow::Result<()>",
            &["&std::env::current_dir()?"],
        )?;
        source
            .select(
                item("Ssr::run_in")
                    .call("load_workspace_at")
                    .argument("root"),
            )?
            .set_value("path")
    })?;
    sources.edit("src/diagnostics.rs", patch_diagnostics_source)?;
    sources.edit("src/flycheck.rs", |source| {
        source.select(item("FlycheckActor::check_command").call("path"))?
            .forward("project_model::Environment::tool_path", &["&self.runtime.environment", "&cargo_options.extra_env"])?;
        source.select(item("FlycheckActor::check_command").call("std::env::var_os"))?.forward("project_model::Environment::var_os", &["&self.runtime.environment"])?;
        source.select(item("FlycheckActor::check_command").call("contains_key"))?.set_value("project_model::Environment::contains_key(&cargo_options.extra_env, \"RUSTUP_TOOLCHAIN\")")?;
        source.select(root())?.mount_module("mod process", "flycheck/process.rs")?;
        source.select(item("CheckMessage"))?.add_attribute("#[derive(Clone)]")?;
        let parameter="runtime: crate::shared_analyzer::SharedAnalyzerRuntimeWeak";
        source.select(item("FlycheckHandle::spawn"))?.add_parameter(parameter)?;
        source.select(item("FlycheckHandle::spawn").call("FlycheckActor::new"))?.add_argument("runtime")?;
        source.select(item("FlycheckActor::new"))?.add_parameter(parameter)?;
        source.select(item("FlycheckActor"))?.add_field(parameter)?;
        source.select(item("FlycheckActor::new").record("FlycheckActor"))?.add_field("runtime")?;
        source.select(item("FlycheckActor").field("toolchain_version"))?.set_type("std::cell::OnceCell<Option<semver::Version>>")?;
        source.select(item("FlycheckActor::new"))?.wrap("{ let toolchain_version = process::cargo_version(&config, &runtime.environment, toolchain_version); _ }")?;
        source.select(item("FlycheckActor::check_command").call("apply_on_command").argument("toolchain_version"))?.set_value("self.cargo_version(cargo_options)")?;
        source.select(item("FlycheckActor").field("command_handle"))?.set_type("Option<process::Subscription>")?;
        source.select(item("FlycheckActor::run").call("CommandHandle::spawn"))?.forward("process::Subscription::spawn",&["&self.runtime.environment", "self.runtime.check_inputs(&self.root, self.config.invocation_strategy() == InvocationStrategy::Once, saved_file.is_some())"])?;
        Ok(())
    })?;
    sources.edit("src/test_runner.rs", |source| {
        let new = item("CargoTestHandle::new");
        source
            .select(new.clone())?
            .add_parameter("sysroot: &project_model::Sysroot")?;
        source
            .select(new.call("toolchain::command"))?
            .set_value("sysroot.tool(Tool::Cargo, root, &options.extra_env).0")
    })?;
    sources.edit("src/global_state.rs", patch_global_state_source)?;
    sources.edit("src/mem_docs.rs", |source| {
        source.select(item("MemDocs::contains"))?.remove()
    })?;
    let pool = sources.read("src/task_pool.rs")?;
    sources.edit("src/main_loop.rs", |source| {
        source
            .select(item("GlobalState::handle_task").call("spawn"))?
            .add_argument("&self.config.environment")?;
        patch_main_loop_source(source, &pool)
    })?;
    sources.edit("src/op_queue.rs", patch_op_queue_source)?;
    sources.edit("src/reload.rs", patch_reload_source)?;
    sources.edit("src/session.rs", patch_session_source)?;
    sources.edit("src/task_pool.rs", patch_task_pool_source)?;
    sources.edit(
        "src/diagnostics/flycheck_to_proto.rs",
        patch_flycheck_to_proto_source,
    )?;
    sources.edit("src/handlers/dispatch.rs", patch_dispatch_source)?;
    sources.edit("src/handlers/notification.rs", patch_notification_source)?;
    sources.edit("src/handlers/request.rs", patch_request_source)?;
    sources.edit("src/bin/main.rs", patch_driver_source)?;
    sources.edit("src/lib.rs", patch_root_source)?;
    patch_slow_tests(sources)?;
    fs::write(
        sources.path("src/upstream-version")?,
        format!("{release} {}", &revision[..8]),
    )?;
    Ok(())
}

fn pinned_upstream(key: &str) -> Result<String, Box<dyn Error>> {
    let manifest: toml::Table = toml::from_str(include_str!("../Cargo.toml"))?;
    manifest
        .get("package")
        .and_then(|value| value.get("metadata"))
        .and_then(|value| value.get("upstream"))
        .and_then(|value| value.get(key))
        .and_then(toml::Value::as_str)
        .map(ToOwned::to_owned)
        .ok_or_else(|| format!("Cargo.toml lacks a [package.metadata.upstream] {key}").into())
}

fn offline_build() -> bool {
    env::var_os("DOCS_RS").is_some()
        || env::var("CARGO_NET_OFFLINE").is_ok_and(|value| value == "true")
}

#[derive(Debug)]
struct GithubUnavailable(String);

impl fmt::Display for GithubUnavailable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Error for GithubUnavailable {}

fn rust_analyzer_release(revision: &str, tag: &str) -> Result<String, Box<dyn Error>> {
    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(30)))
        .build()
        .new_agent();
    verify_rust_analyzer_release_tag(&agent, revision, tag)?;
    let runs = github_get(
        &agent,
        &format!(
            "/repos/{RA_REPOSITORY}/actions/workflows/release.yaml/runs\
             ?head_sha={revision}&branch=release&status=success"
        ),
    )?;
    let numbers = runs
        .get("workflow_runs")
        .and_then(serde_json::Value::as_array)
        .ok_or("GitHub workflow runs response has no workflow_runs array")?
        .iter()
        .filter_map(|run| run.get("run_number")?.as_u64())
        .collect::<Vec<_>>();
    match numbers.as_slice() {
        [number] => Ok(format!("v0.3.{number}")),
        [] => Err(GithubUnavailable(format!(
            "no release workflow run records commit {revision}; GitHub retains run history \
             for about 400 days"
        ))
        .into()),
        numbers => Err(format!(
            "multiple release workflow runs record commit {revision}: {}",
            numbers
                .iter()
                .map(u64::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        )
        .into()),
    }
}

fn verify_rust_analyzer_release_tag(
    agent: &ureq::Agent,
    revision: &str,
    tag: &str,
) -> Result<(), Box<dyn Error>> {
    let reference = github_get(agent, &format!("/repos/{RA_REPOSITORY}/git/ref/tags/{tag}"))?;
    let object = reference
        .get("object")
        .ok_or("GitHub tag response has no object")?;
    if object.get("type").and_then(serde_json::Value::as_str) != Some("commit") {
        return Err(format!("rust-analyzer release tag {tag} is not a commit ref").into());
    }
    let tag_revision = object
        .get("sha")
        .and_then(serde_json::Value::as_str)
        .ok_or("GitHub tag response has no commit SHA")?;
    if tag_revision != revision {
        return Err(format!(
            "rust-analyzer release tag {tag} points to commit {tag_revision}, not {revision}"
        )
        .into());
    }
    Ok(())
}

fn github_get(agent: &ureq::Agent, path: &str) -> Result<serde_json::Value, Box<dyn Error>> {
    let url = format!("https://api.github.com{path}");
    let mut request = agent
        .get(&url)
        .header("Accept", "application/vnd.github+json")
        .header(
            "User-Agent",
            "analyzed (https://github.com/zetaloop/analyzed)",
        )
        .header("X-GitHub-Api-Version", "2026-03-10");
    if let Ok(token) = env::var("GITHUB_TOKEN") {
        request = request.header("Authorization", format!("Bearer {token}"));
    }
    let mut response = match request.call() {
        Ok(response) => response,
        Err(ureq::Error::StatusCode(403 | 429)) if env::var_os("GITHUB_TOKEN").is_none() => {
            return Err(GithubUnavailable(format!(
                "GitHub API request to {path} was rate limited (60 requests/hour unauthenticated); \
                 set GITHUB_TOKEN to raise the limit"
            ))
            .into());
        }
        Err(error @ ureq::Error::StatusCode(_)) => return Err(error.into()),
        Err(error) => {
            return Err(
                GithubUnavailable(format!("GitHub API request to {path} failed: {error}")).into(),
            );
        }
    };
    Ok(serde_json::from_str(
        &response.body_mut().read_to_string()?,
    )?)
}

fn patch_root_source(source: &mut Source) -> Result<(), Box<dyn Error>> {
    source
        .select(item("DHAT_PROFILER"))?
        .set_type("std::sync::Mutex<Option<(dhat::Profiler, paths::AbsPathBuf)>>")?;
    for (declaration, file_name) in [
        ("pub mod shared_analyzer", "shared_analyzer.rs"),
        (
            "pub(crate) mod shared_global_state",
            "shared_global_state.rs",
        ),
        ("pub(crate) mod shared_reload", "shared_reload.rs"),
        (
            "pub(crate) mod shared_notification",
            "shared_notification.rs",
        ),
    ] {
        source
            .select(root())?
            .mount_module(declaration, file_name)?;
    }
    source
        .select(root())?
        .mount_module("pub mod driver", "bin/main.rs")?;
    source.select(root())?.add_use(
        "pub use shared_analyzer::{
    RUST_ANALYZER_VERSION,
    SharedAnalyzerBackendKey, SharedAnalyzerCargoConfigKey,
    SharedAnalyzerBackendSnapshot, SharedAnalyzerLoadKey,
    SharedAnalyzerProcMacroServerKey, SharedAnalyzerRegistry,
    SharedAnalyzerViewKey, WorkspaceSummary,
    run_shared_rust_analyzer_lsp_session, run_shared_rust_analyzer_lsp_session_with_config,
    shared_analyzer_registry,
};",
    )
}

fn patch_config_source(source: &mut Source) -> Result<(), Box<dyn Error>> {
    source
        .select(item("Config::check_extra_env").call("extend"))?
        .set_value(
            "project_model::Environment::extend(&mut extra_env, self.check_extraEnv(source_root))",
        )?;
    source
        .select(item("Config"))?
        .add_field("pub(crate) user_config_dir: Option<AbsPathBuf>")?;
    source
        .select(item("Config::new").record("Config"))?
        .add_field("user_config_dir: Self::user_config_dir_path()")?;
    source
        .select(item("Config"))?
        .add_field("pub(crate) environment: project_model::Environment")?;
    source
        .select(item("Config::new").record("Config"))?
        .add_field("environment: Default::default()")?;
    source
        .select(item("Config::cargo").record("CargoConfig"))?
        .add_field("environment: self.environment.with_overrides(self.extra_env(source_root))")?;
    for function in [
        "generate_package_json_config",
        "generate_config_documentation",
    ] {
        source.select(item(function))?.add_attribute(
            "#[ignore = \"regenerates files from the rust-analyzer source tree\"]",
        )?;
    }
    Ok(())
}

fn patch_discover_source(source: &mut Source) -> Result<(), Box<dyn Error>> {
    source
        .select(item("DiscoverCommand::spawn"))?
        .add_parameter("environment: &project_model::Environment")?;
    source
        .select(item("DiscoverCommand::spawn").call("toolchain::command"))?
        .wrap("environment.command(_).0")?;
    source
        .select(item("DiscoverArgument").variant("Buildfile"))?
        .add_attribute("#[allow(dead_code)]")?;
    Ok(())
}

fn patch_diagnostics_source(source: &mut Source) -> Result<(), Box<dyn Error>> {
    source
        .select(item("fetch_native_diagnostics"))?
        .rename("_fetch_native_diagnostics")?;
    source
        .select(root())?
        .add_use("pub(crate) use crate::main_loop::session::fetch_native_diagnostics;")?;
    Ok(())
}

fn patch_global_state_source(source: &mut Source) -> Result<(), Box<dyn Error>> {
    let process = item("GlobalState::process_changes");
    let user = process
        .clone()
        .binding("user_config_path")
        .value()
        .closure()
        .body();
    source.select(user)?.extract(
        "pub(crate) fn user_config_path(&self) -> Option<AbsPathBuf>",
        &[],
    )?;
    source
        .select(item("GlobalState::user_config_path").call("Config::user_config_dir_path"))?
        .set_value("self.config.user_config_dir.clone()")?;
    source
        .select(process.clone().binding("workspace_ratoml_paths").value())?
        .extract(
            "pub(crate) fn workspace_ratoml_paths(&self) -> Vec<VfsPath>",
            &[],
        )?;
    source
        .select(item("workspace_ratoml_paths").call("VfsPath::from"))?
        .wrap("crate::shared_analyzer::normalize_vfs_path(&_)")?;
    let classify = process
        .if_expr()
        .has(root().condition().references("source_root.is_library"));
    for method in ["change_workspace_ratoml", "change_ratoml"] {
        source
            .select(
                classify
                    .clone()
                    .call(method)
                    .has(root().call("file_text"))
                    .call("Some"),
            )?
            .set_value("text")?;
    }
    source
        .select(classify.clone())?
        .set_condition("!is_library")?;
    source.select(item("GlobalState::process_changes").if_expr().has(root().condition().references("is_library")))?.extract("pub(crate) fn apply_ratoml(change: &mut ConfigChange, workspace_ratoml_paths: &[VfsPath], vfs_path: VfsPath, source_root_id: SourceRootId, is_library: bool, text: Option<Arc<str>>)", &["&mut change","&workspace_ratoml_paths","vfs_path","source_root_id","source_root.is_library","Some(db.file_text(file_id).text(db).clone())"])?;
    for import in [
        "std::ops::Not",
        "AssertUnwindSafe",
        "AnalysisHost",
        "Cancellable",
        "SourceDatabase",
        "all_crates",
        "Revision",
        "RwLockUpgradableReadGuard",
        "RwLockWriteGuard",
        "MappedRwLockReadGuard",
        "RwLockReadGuard",
        "thread",
        "Level",
        "span",
        "trace",
        "ChangeKind",
        "Vfs",
        "AnchoredPathBuf",
        "LineIndex",
        "url_from_abs_path",
        "priming_scope",
        "reload",
    ] {
        source.select(root().import(import))?.remove()?;
    }
    source
        .select(root().implementation("GlobalState").implementing("Drop"))?
        .remove()?;
    for field in [
        "pub(crate) shared: crate::shared_analyzer::SharedAnalyzerRuntime",
        "pub(crate) reload_id: Option<u64>",
        "pub(crate) adopted: bool",
    ] {
        source
            .select(item("FetchWorkspaceResponse"))?
            .add_field(field)?;
    }
    for field in [
        "pub(crate) rebuild_id: Option<u64>",
        "pub(crate) reload: bool",
    ] {
        source
            .select(item("FetchBuildDataResponse"))?
            .add_field(field)?;
    }
    source
        .select(item("FetchWorkspaceResponse"))?
        .add_attribute("#[derive(Debug)]")?;
    source
        .select(item("GlobalStateSnapshot"))?
        .add_field("pub(crate) shared: crate::shared_analyzer::SharedAnalyzerRuntime")?;
    for field in ["mem_docs", "minicore"] {
        source
            .select(item("GlobalStateSnapshot").field(field))?
            .set_visibility("pub(crate)")?;
    }
    source
        .select(item("GlobalState::new"))?
        .add_parameter("shared: crate::shared_analyzer::SharedAnalyzerRuntime")?;
    for (declaration, initializer) in [
        (
            "shared: crate::shared_analyzer::SharedAnalyzerRuntime",
            "shared",
        ),
        ("reload_workspace: bool", "reload_workspace: false"),
        ("rebuild_proc_macros: bool", "rebuild_proc_macros: false"),
        ("rebuild_queued: bool", "rebuild_queued: false"),
        (
            "rebuilding_proc_macros: Option<u64>",
            "rebuilding_proc_macros: None",
        ),
        ("proc_macro_rebuild_id: u64", "proc_macro_rebuild_id: 0"),
        (
            "build_data_response_current: bool",
            "build_data_response_current: false",
        ),
        ("build_data_adoption: bool", "build_data_adoption: false"),
        (
            "build_data_rebuild_id: Option<u64>",
            "build_data_rebuild_id: None",
        ),
        ("build_data_reload: bool", "build_data_reload: false"),
        (
            "build_data_operation: Option<crate::shared_analyzer::SharedAnalyzerOperationToken>",
            "build_data_operation: None",
        ),
        (
            "proc_macro_operation: Option<crate::shared_analyzer::SharedAnalyzerOperationToken>",
            "proc_macro_operation: None",
        ),
        ("reload_pending: bool", "reload_pending: false"),
        (
            "proc_macro_clients_failed: bool",
            "proc_macro_clients_failed: false",
        ),
        ("workspace_reload_id: u64", "workspace_reload_id: 0"),
        (
            "handled_workspace_reload: Option<u64>",
            "handled_workspace_reload: None",
        ),
        (
            "workspace_adoption: Option<Arc<Vec<ProjectWorkspace>>>",
            "workspace_adoption: None",
        ),
    ] {
        source
            .select(item("GlobalState"))?
            .add_field(&format!("pub(crate) {declaration}"))?;
        source
            .select(item("GlobalState::new").record("GlobalState"))?
            .add_field(initializer)?;
    }
    for field in ["analysis_host", "last_gc_revision", "cancellation_pool"] {
        source.select(item("GlobalState").field(field))?.remove()?;
        source
            .select(item("GlobalState::new").record("GlobalState").field(field))?
            .remove()?;
    }
    for target in [
        item("GlobalState").field("vfs"),
        item("GlobalStateSnapshot").field("vfs"),
        item("GlobalState::new").record("GlobalState").field("vfs"),
        item("GlobalState::snapshot")
            .record("GlobalStateSnapshot")
            .field("vfs"),
    ] {
        source.select(target)?.remove()?;
    }
    for import in ["RwLock", "LineEndings", "FileId"] {
        source.select(root().import(import))?.remove()?;
    }
    source
        .select(item("GlobalState"))?
        .add_field("pub(crate) changed_paths: Vec<crate::shared_analyzer::ChangedPath>")?;
    source
        .select(item("GlobalState::new").record("GlobalState"))?
        .add_field("changed_paths: Vec::new()")?;
    let constructor = item("GlobalState::new");
    for (name, formatting) in [("task_pool", "false"), ("fmt_pool", "true")] {
        source
            .select(
                constructor
                    .clone()
                    .binding(name)
                    .value()
                    .call("TaskPool::new_with_threads"),
            )?
            .add_argument(formatting)?;
    }
    source
        .select(item("GlobalState").field("loader"))?
        .set_type("crate::shared_analyzer::LoaderHandle")?;
    source
        .select(constructor.clone().binding("loader").value())?
        .set_value("shared.loader()")?;
    for binding in ["cancellation_pool", "last_gc_revision"] {
        source
            .select(constructor.clone().body().region(
                root().binding(binding).before(),
                root().binding(binding).after(),
            ))?
            .remove()?;
    }
    source
        .select(
            constructor.clone().body().region(
                root().binding("analysis_host").before(),
                root()
                    .if_expr()
                    .has(root().condition().call("lru_query_capacities_config"))
                    .after(),
            ),
        )?
        .remove()?;
    source.select(constructor)?.rename("initialize")?;
    source
        .select(
            item("GlobalState::snapshot")
                .record("GlobalStateSnapshot")
                .field("analysis"),
        )?
        .set_value("self.shared.analysis()")?;
    source
        .select(item("GlobalState::snapshot").record("GlobalStateSnapshot"))?
        .add_field("shared: self.shared.clone()")?;
    source.select(item("GlobalStateSnapshot::target_spec_for_file").region(root().for_loop().before(), root().end()))?
        .extract("pub(crate) fn target_spec_from_workspaces(&self, path: &paths::AbsPath, crate_id: Crate) -> Option<TargetSpec>", &["path", "crate_id"])?;
    source
        .select(item("GlobalState::compute_priming_scope").body().region(
            root().binding("seed").before(),
            root().for_loop().has(arm("ProjectWorkspaceKind::Cargo")).after(),
        ))?
        .outputs(["seed"])
        .extract("pub(crate) fn priming_seeds(&self, root_to_crate: &FxHashMap<AbsPathBuf, Vec<Crate>>) -> FxHashSet<Crate>", &["&root_to_crate"])?;
    for name in [
        "vfs_read",
        "target_spec_for_file",
        "url_to_file_id",
        "file_id_to_url",
        "vfs_path_to_file_id",
        "file_line_index",
        "file_version",
        "anchored_path",
        "file_id_to_file_path",
        "file_exists",
    ] {
        source
            .select(item(&format!("GlobalStateSnapshot::{name}")))?
            .remove()?;
    }
    for name in ["compute_priming_scope", "process_changes"] {
        source
            .select(item(&format!("GlobalState::{name}")))?
            .remove()?;
    }
    for name in ["file_id_to_url", "url_to_file_id", "vfs_path_to_file_id"] {
        source.select(item(name))?.remove()?;
    }
    source
        .select(item("enqueue_workspace_fetch"))?
        .set_visibility("pub(crate)")?;
    Ok(())
}

fn patch_main_loop_source(source: &mut Source, pool: &Source) -> Result<(), Box<dyn Error>> {
    let files = item("GlobalState::handle_vfs_msg");
    source.select(root().import("VfsPath"))?.remove()?;
    source.describe("Event::Vfs(message)")?;
    source
        .select(item("Event").variant("Vfs").field("message"))?
        .set_type("crate::shared_analyzer::DiskEvent")?;
    source
        .select(files.clone().parameter("message"))?
        .set_type("crate::shared_analyzer::DiskEvent")?;
    source
        .select(files.clone().body().region(
            root().binding("is_changed").before(),
            root().binding("is_changed").after(),
        ))?
        .remove()?;
    let changes = files.clone().arm("vfs::loader::Message::Changed");
    source
        .select(changes.clone().body())?
        .set_value("{ self.debounce_workspace_fetch(); self.changed_paths.extend(files); }")?;
    source
        .select(changes)?
        .set_binding("crate::shared_analyzer::DiskEvent::Files(files)")?;
    source
        .select(files.arm("vfs::loader::Message::Progress"))?
        .set_binding(
            "crate::shared_analyzer::DiskEvent::Progress { n_total, n_done, dir, config_version }",
        )?;
    for import in [
        "SourceDatabase",
        "FetchWorkspaceResponse",
        "file_id_to_url",
        "url_to_file_id",
    ] {
        source.select(root().import(import))?.remove()?;
    }
    let spawn = pool.declaration(
        root()
            .implementation("TaskPool<T>")
            .item("spawn")
            .parameter("task"),
    )?;
    let spawn_with_sender = pool.declaration(
        root()
            .implementation("TaskPool<T>")
            .item("spawn_with_sender")
            .parameter("task"),
    )?;
    source.select(root())?.add_use("pub use crate::shared_analyzer::run_shared_rust_analyzer_lsp_session_with_config as main_loop;")?;
    source.select(item("main_loop"))?.rename("run")?;
    source
        .select(item("run").call("GlobalState::new"))?
        .wrap("{ session::initialize_rayon(); _? }")?;
    let profile = item("run")
        .if_expr()
        .has(root().condition().call("dhat_output_file"));
    source.select(profile.clone().call("build"))?.extract(
        "pub(super) fn start_profiler(dhat_output_file: &paths::AbsPathBuf) -> dhat::Profiler",
        &["&dhat_output_file"],
    )?;
    source
        .select(
            item("start_profiler")
                .call("file_name")
                .argument("file_name"),
        )?
        .set_value("dhat_output_file")?;
    source
        .select(profile)?
        .set_value("session::initialize_profiler(config.dhat_output_file())")?;
    source.select(item("Event"))?.set_visibility("pub(crate)")?;
    for variant in [
        "SharedReloadReady(crate::shared_analyzer::SharedAnalyzerOperationToken)",
        "SharedRebuildReady(crate::shared_analyzer::SharedAnalyzerOperationToken)",
        "SharedBuildDataReady(String, crate::shared_analyzer::SharedAnalyzerOperationToken)",
        "SharedProcMacrosReady(String, crate::shared_analyzer::SharedAnalyzerOperationToken)",
        "WorkspaceUpdated(crate::shared_analyzer::SharedAnalyzerRuntime)",
        "RetryDeferred(DeferredTask)",
        "RetryDiscoverTests(Vec<FileId>)",
    ] {
        source.select(item("Task"))?.add_variant(variant)?;
    }
    source
        .select(item("DiscoverProjectParam").variant("Buildfile"))?
        .add_attribute("#[allow(dead_code)]")?;
    source
        .select(item("GlobalState::handle_event"))?
        .rename("_handle_event")?;
    for (name, signature) in [
        (
            "GlobalState::update_diagnostics",
            "fn spawn_native_diagnostics(&mut self, generation: DiagnosticsGeneration, subscriptions: std::sync::Arc<[FileId]>)",
        ),
        (
            "GlobalState::update_tests",
            "fn spawn_discover_tests(&mut self, subscriptions: Vec<FileId>)",
        ),
    ] {
        source
            .select(item(name).body().region(
                root().child(root().binding("subscriptions")).after(),
                root().end(),
            ))?
            .retain()?;
        source.select(item(name))?.set_signature(signature)?;
    }
    source
        .select(
            item("GlobalState::spawn_native_diagnostics")
                .for_loop()
                .call("snapshot"),
        )?
        .redirect("pending_snapshot")?;

    let task = item("GlobalState::spawn_discover_tests")
        .call("spawn")
        .argument(&spawn);
    source
        .select(task.clone().call("snapshot"))?
        .redirect("pending_snapshot")?;
    let callback = task.child(root().closure());
    source
        .select(callback.clone())?
        .add_parameter("snapshot: _")?;
    source
        .select(callback)?
        .wrap("crate::main_loop::session::discover_tests(snapshot, subscriptions.clone(), _)")?;
    source
        .select(item("GlobalState::spawn_discover_tests").call("spawn"))?
        .redirect("spawn_with_sender")?;

    let prime = item("GlobalState::prime_caches");
    source
        .select(prime.clone().call("AssertUnwindSafe"))?
        .set_value("AssertUnwindSafe(self.shared.pending_analysis())")?;
    source
        .select(prime.call("parallel_prime_caches"))?
        .wrap("crate::main_loop::session::prime_caches(&analysis, |analysis| _)")?;

    for (variant, template, parameter) in [
        (
            "DeferredTask::CheckIfIndexed",
            "crate::main_loop::session::check_if_indexed(snap, uri.clone(), _)",
            "snap: _",
        ),
        (
            "DeferredTask::CheckProcMacroSources",
            "crate::main_loop::session::check_proc_macro_sources(analysis, modified_rust_files.clone(), _)",
            "analysis: _",
        ),
    ] {
        let scope = item("GlobalState::handle_deferred_task").arm(variant);
        source
            .select(scope.clone().call("snapshot"))?
            .redirect("pending_snapshot")?;
        let callback = scope
            .call("spawn_with_sender")
            .argument(&spawn_with_sender)
            .closure()
            .has(root().parameter("sender"));
        source
            .select(callback.clone())?
            .at(root().parameter("sender").before())
            .add_parameter(parameter)?;
        source.select(callback)?.wrap(template)?;
    }

    source
        .select(
            item("GlobalState::_handle_event")
                .arm("PrimeCachesProgress::End")
                .call("trigger_garbage_collection"),
        )?
        .set_value("self.mark_prime_caches_gc()")?;
    let event = item("GlobalState::_handle_event");
    source
        .select(
            event.clone().region(
                root().binding("current_revision").before(),
                root()
                    .if_expr()
                    .has(root().condition().references("self.last_gc_revision"))
                    .after(),
            ),
        )?
        .remove()?;
    source
        .select(event.clone().binding("gc_elapsed"))?
        .set_value("None::<Duration>")?;
    source
        .select(event.binding("gc_elapsed"))?
        .set_binding("gc_elapsed")?;
    source
        .select(
            item("GlobalState::_handle_event")
                .if_expr()
                .has(root().condition().call("take_changes"))
                .for_loop()
                .body(),
        )?
        .set_value("{ self.publish_changed_diagnostics(file_id); }")?;
    source
        .select(
            item("GlobalState::handle_flycheck_msg")
                .arm("FlycheckMessage::AddDiagnostic")
                .call("url_to_file_id"),
        )?
        .set_value("self.shared.base_url_to_file_id(&diag.url)")?;
    let end = item("GlobalState::handle_task").arm("ProjectWorkspaceProgress::End");
    source
        .select(end.clone().pattern("ProjectWorkspaceProgress::End"))?
        .set_binding("ProjectWorkspaceProgress::End(resp)")?;
    source
        .select(
            end.body()
                .region(root().binding("resp").after(), root().end()),
        )?
        .retain()?;
    for field in [
        "rebuild_id: self.build_data_rebuild_id",
        "reload: self.build_data_reload",
    ] {
        source
            .select(item("GlobalState::handle_task").record("FetchBuildDataResponse"))?
            .add_field(field)?;
    }
    source
        .select(item("GlobalState::handle_task"))?
        .set_visibility("pub(crate)")?;
    source
        .select(
            item("GlobalState::handle_task")
                .arm("ProcMacroProgress::End")
                .body(),
        )?
        .set_value("self.finish_proc_macros(change, &mut cancellation_time)")?;
    source
        .select(
            item("GlobalState::handle_task")
                .match_expr()
                .has(arm("Task::Response")),
        )?
        .add_arm("task => return self.handle_shared_task(task)")?;
    source
        .select(root())?
        .mount_module("pub(crate) mod session", "main_loop/session.rs")?;
    Ok(())
}

fn patch_session_source(source: &mut Source) -> Result<(), Box<dyn Error>> {
    source
        .select(root())?
        .add_use("pub use crate::main_loop::run as main_loop;")?;
    source
        .select(item("run_session").call("crate::main_loop"))?
        .redirect("self::main_loop")?;
    source
        .select(
            item("run_session")
                .if_expr()
                .has(root().condition().call("discover_workspace_config")),
        )?
        .extract(
            "pub(crate) fn discover_workspaces(config: &mut Config)",
            &["&mut config"],
        )?;
    source.select(item("run_session").call("env::current_dir"))?.wrap(
        "if let IoThreads::External { current_dir, .. } = &io_threads { Ok(current_dir.clone()) } else { _ }"
    )?;
    source
        .select(item("run_session").call("Config::new"))?
        .wrap(
            "{
            let mut config = _;
            if let IoThreads::External { environment, user_config_dir, .. } = &io_threads {
                config.environment = environment.clone();
                config.user_config_dir = user_config_dir.clone();
            }
            config
        }",
        )?;
    source
        .select(item("IoThreads"))?
        .add_variant("External { environment: project_model::Environment, current_dir: PathBuf, user_config_dir: Option<AbsPathBuf> }")?;
    source
        .select(
            item("IoThreads::join")
                .match_expr()
                .has(arm("IoThreads::Stdio")),
        )?
        .add_arm("IoThreads::External { .. } => Ok(())")?;
    Ok(())
}

fn patch_op_queue_source(source: &mut Source) -> Result<(), Box<dyn Error>> {
    source
        .select(item("OpQueue").field("last_op_result"))?
        .set_visibility("pub(crate)")?;
    Ok(())
}

fn patch_reload_source(source: &mut Source) -> Result<(), Box<dyn Error>> {
    source
        .select(
            item("GlobalState::reload_flycheck")
                .call("clone")
                .references("ws"),
        )?
        .set_value("ws.cargo_version().cloned()")?;
    for variant in ["Once", "PerWorkspace"] {
        source
            .select(
                item("GlobalState::reload_flycheck")
                    .arm(&format!("crate::flycheck::InvocationStrategy::{variant}"))
                    .call("FlycheckHandle::spawn"),
            )?
            .add_argument("self.shared.downgrade()")?;
    }
    let build = item("GlobalState::fetch_build_data");
    source
        .select(build.clone())?
        .add_parameter("build: crate::shared_analyzer::BuildRequest")?;
    source
        .select(build.call("ProjectWorkspace::run_all_build_scripts"))?
        .forward("crate::shared_analyzer::BuildRequest::run", &["&build"])?;
    let switch = item("GlobalState::switch_workspaces");
    for call in ["iter::once", "ProjectFolders::new"] {
        source
            .select(
                switch
                    .clone()
                    .call(call)
                    .call("Config::user_config_dir_path"),
            )?
            .set_value("self.config.user_config_dir")?;
    }
    source
        .select(switch.clone().binding("watch").value())?
        .set_value("project_folders.watch")?;
    let configure = switch.clone().call("set_config");
    for argument in [
        "matches!(files_config.watcher, FilesWatcher::Server)",
        "&self.shared",
    ] {
        source.select(configure.clone())?.add_argument(argument)?;
    }
    for import in ["mem", "ChangeWithProcMacros", "ProcMacroClient"] {
        source.select(root().import(import))?.remove()?;
    }
    source.describe("ProjectWorkspaceProgress::End(workspaces, force_crate_graph_reload)")?;
    let end = item("ProjectWorkspaceProgress").variant("End");
    source
        .select(end.clone().field("workspaces"))?
        .set_type("FetchWorkspaceResponse")?;
    source
        .select(end.field("force_crate_graph_reload"))?
        .remove()?;
    source.describe("ProcMacroProgress::End(change)")?;
    source
        .select(item("ProcMacroProgress").variant("End").field("change"))?
        .set_type("crate::shared_analyzer::SharedProcMacroLoadResponse")?;
    source.select(item("fetch_proc_macros"))?.remove()?;
    source.select(item("eq_ignore_underscore"))?.remove()?;
    source.select(root().import("load_proc_macro"))?.remove()?;
    source
        .select(root().import("ProcMacrosBuilder"))?
        .remove()?;
    source
        .select(
            item("GlobalState::update_configuration")
                .if_expr()
                .has(root().condition().call("linked_or_discovered_projects")),
        )?
        .extract(
            "pub(crate) fn update_project_configuration(&mut self, old_config: &Config)",
            &["&old_config"],
        )?;
    source
        .select(
            item("GlobalState::update_configuration").body().region(
                root()
                    .if_expr()
                    .has(root().condition().call("cargo"))
                    .before(),
                root().end(),
            ),
        )?
        .extract(
            "pub(crate) fn update_cargo_configuration(&mut self, old_config: &Config)",
            &["&old_config"],
        )?;
    source
        .select(item("GlobalState::update_configuration"))?
        .remove()?;
    source
        .select(
            item("GlobalState::recreate_crate_graph")
                .call("collect")
                .has(arm("ProjectWorkspaceKind::DetachedFile")),
        )?
        .extract(
            "pub(crate) fn collect_detached_files(&self) -> rustc_hash::FxHashSet<ManifestPath>",
            &[],
        )?;
    source
        .select(item("GlobalState::recreate_crate_graph"))?
        .remove()?;
    source
        .select(root().import("ProcMacroLoadingError"))?
        .remove()?;
    source
        .select(item("GlobalState::fetch_workspaces"))?
        .remove()?;
    for import in [
        "AbsPathBuf",
        "DiscoverProjectParam",
        "LinkedProject",
        "debug",
    ] {
        source.select(root().import(import))?.remove()?;
    }
    source
        .select(item("GlobalState::fetch_build_data"))?
        .rename("_fetch_build_data")?;
    source
        .select(item("reload_flycheck"))?
        .set_visibility("pub(crate)")?;
    for response in ["FetchWorkspaceResponse", "FetchBuildDataResponse"] {
        source
            .select(item("GlobalState::switch_workspaces").pattern(response))?
            .add_rest()?;
    }
    source
        .select(
            item("GlobalState::switch_workspaces")
                .body()
                .child(root().call("recreate_crate_graph")),
        )?
        .redirect("recreate_crate_graph_from_shared")?;
    source
        .select(item("GlobalState::switch_workspaces"))?
        .rename("_switch_workspaces")?;
    source
        .select(
            item("GlobalState::_switch_workspaces")
                .if_expr()
                .has(root().condition().call("expand_proc_macros")),
        )?
        .set_value("self.set_proc_macro_clients(same_workspaces)")?;
    Ok(())
}

fn patch_dispatch_source(source: &mut Source) -> Result<(), Box<dyn Error>> {
    source
        .select(root())?
        .mount_module("mod shared_dispatch", "shared_dispatch.rs")?;
    source
        .select(item("on_with_thread_intent").call("snapshot"))?
        .redirect("pending_snapshot")?;
    let callback = item("on_with_thread_intent")
        .call("spawn")
        .child(root().closure());
    source.select(callback.clone())?.add_parameter("world: _")?;
    source
        .select(callback.clone().call("f"))?
        .wrap("{ let world = world?; _ }")?;
    source.select(callback)?.wrap(
        "crate::handlers::dispatch::shared_dispatch::on_with_thread_intent::<RUSTFMT>(world, req.clone(), _)",
    )?;
    Ok(())
}

fn patch_request_source(source: &mut Source) -> Result<(), Box<dyn Error>> {
    source
        .select(item("handle_run_test").call("as_ref").references("ws"))?
        .set_value("ws.cargo_version()")?;
    source
        .select(item("handle_run_test").call("CargoTestHandle::new"))?
        .add_argument("&ws.sysroot")?;
    let format = item("run_rustfmt");
    for method in ["handle_formatting", "handle_range_formatting"] {
        source
            .select(item(method).call("run_rustfmt").argument("snap"))?
            .set_value("snap")?;
    }
    source
        .select(format.clone().parameter("snap"))?
        .set_type("GlobalStateSnapshot")?;
    source
        .select(format.clone().parameter("snap"))?
        .set_binding("snapshot")?;
    source
        .select(format.clone().body())?
        .wrap("{ let snap = &snapshot; _ }")?;
    source
        .select(format.clone().call("spawn"))?
        .wrap("{ drop(snapshot); _ }")?;
    source.select(format.clone().call("path"))?.forward(
        "project_model::Environment::tool_path",
        &[
            "&snap.config.environment",
            "snap.config.extra_env(source_root_id)",
        ],
    )?;
    source
        .select(
            format
                .binding("command")
                .value()
                .has(root().call("rustfmt")),
        )?
        .wrap("snap.config.environment.command(_)")?;
    let save = item("handle_memory_usage")
        .if_expr()
        .has(root().condition().call("dhat_output_file"));
    source
        .select(save.clone().call("take"))?
        .wrap("_.unzip()")?;
    source
        .select(save.clone().call("drop"))?
        .set_value("drop(old_profiler.0)")?;
    source
        .select(save.clone().call("build"))?
        .wrap("(_, dhat_output_file.clone())")?;
    source.select(save.call("Ok"))?.wrap(
        "match old_profiler.1 { Some(dhat_output_file) => _, None => Ok(format!(\"Memory profiling started for {dhat_output_file}.\")) }"
    )?;
    for name in ["handle_workspace_reload", "handle_proc_macros_rebuild"] {
        let replacement = format!("_{name}");
        source.select(item(name))?.rename(&replacement)?;
        source
            .select(item(&replacement))?
            .add_attribute("#[allow(dead_code)]")?;
        source
            .select(root())?
            .add_use(&format!("pub(crate) use crate::shared_reload::{name};"))?;
    }
    Ok(())
}

fn patch_flycheck_to_proto_source(source: &mut Source) -> Result<(), Box<dyn Error>> {
    source
        .select(item("tests::check_with_config").call("GlobalState::new"))?
        .wrap("_.unwrap()")?;
    source.select(item("location"))?.rename("_location")?;
    source
        .select(root())?
        .add_use("use self::flycheck_location::location;")?;
    source
        .select(root())?
        .mount_module("mod flycheck_location", "flycheck_location.rs")?;
    Ok(())
}

fn patch_notification_source(source: &mut Source) -> Result<(), Box<dyn Error>> {
    let open = item("handle_did_open_text_document");
    source
        .select(open.clone().call("insert_excluded_file"))?
        .remove()?;
    source.select(open.clone().if_expr().has(root().condition().call("path_is_library")))?.set_value("if !state.source_root_config.path_is_library(&path) { state.document_changed(path.clone()); }")?;
    let edit = item("handle_did_change_text_document");
    source
        .select(edit.clone().call("set_file_contents"))?
        .set_value("state.document_changed(path)")?;
    source
        .select(edit.call("clone_from"))?
        .set_value("*data = new_contents")?;

    source
        .select(
            item("handle_did_close_text_document")
                .if_expr()
                .has(root().condition().references("state.vfs")),
        )?
        .set_value("crate::shared_notification::clear_native_diagnostics_for_closed_file(state, path.clone())")?;
    let flycheck = item("run_flycheck");
    source
        .select(flycheck.clone().binding("file_id").value())?
        .set_value("state.shared.flycheck_file(&vfs_path)")?;
    source
        .select(
            flycheck
                .clone()
                .pattern("Some")
                .has(root().pattern("FileExcluded::No")),
        )?
        .set_binding("Some(file_id)")?;
    source
        .select(flycheck.clone().call("snapshot"))?
        .redirect("pending_snapshot")?;
    let spawn = flycheck;
    for (variant, helper) in [
        ("InvocationStrategy::Once", "activate_flycheck"),
        (
            "InvocationStrategy::PerWorkspace",
            "select_flycheck_per_workspace",
        ),
    ] {
        let callback = spawn
            .clone()
            .arm(variant)
            .call("Box::new")
            .child(root().closure());
        source.select(callback.clone())?.add_parameter("world: _")?;
        source
            .select(callback)?
            .wrap(&format!("crate::shared_notification::{helper}(world, _)"))?;
    }
    source
        .select(item("handle_did_save_text_document"))?
        .rename("_handle_did_save_text_document")?;
    source
        .select(root())?
        .add_use("pub(crate) use crate::shared_notification::handle_did_save_text_document;")?;
    Ok(())
}

fn patch_task_pool_source(source: &mut Source) -> Result<(), Box<dyn Error>> {
    source
        .select(root())?
        .mount_module("mod workers", "task_pool/workers.rs")?;
    source.select(root().import("Pool"))?.remove()?;
    source
        .select(item("TaskPool").field("pool"))?
        .set_type("workers::Workers")?;
    let new = item("new_with_threads");
    source
        .select(new.clone())?
        .add_parameter("formatting: bool")?;
    source
        .select(new.clone().call("Pool::new"))?
        .add_argument("formatting")?;
    source
        .select(new.call("Pool::new"))?
        .redirect("workers::Workers::new")?;
    source
        .select(item("TaskPool").field("sender"))?
        .set_visibility("pub(crate)")?;
    Ok(())
}

fn patch_driver_source(source: &mut Source) -> Result<(), Box<dyn Error>> {
    for name in ["main", "setup_logging"] {
        source.select(item(name))?.set_visibility("pub")?;
    }
    let dispatch = item("actual_main");
    source
        .select(dispatch.clone().call("with_extra_thread"))?
        .extract("fn start_server() -> anyhow::Result<()>", &[])?;
    source
        .select(dispatch.clone().call("start_server"))?
        .set_value("start(flags.log_file)")?;
    source
        .select(dispatch.clone().if_expr().has(root().condition().call("setup_logging")))?
        .set_condition("!matches!(&flags.subcommand, flags::RustAnalyzerCmd::LspServer(cmd) if !cmd.print_config_schema && !cmd.version) && let Err(e) = setup_logging(flags.log_file.clone())")?;
    source
        .select(
            dispatch
                .clone()
                .body()
                .region(root().binding("flags").after(), root().end()),
        )?
        .retain()?;
    source.select(dispatch)?.set_signature(
        "pub fn run(flags: flags::RustAnalyzer, start: fn(Option<PathBuf>) -> anyhow::Result<()>) -> anyhow::Result<ExitCode>",
    )?;
    let start = item("start_server");
    source
        .select(start.clone())?
        .add_parameter("log_file: Option<PathBuf>")?;
    source.select(start.call("with_extra_thread"))?.wrap(
        r#"{
            if let Err(e) = setup_logging(log_file) {
                eprintln!("Failed to setup logging: {e:#}");
            }
            _
        }"#,
    )?;
    source
        .select(item("main").call("actual_main"))?
        .set_value("run(flags::RustAnalyzer::from_env_or_exit(), start_server)")?;
    source
        .select(root())?
        .add_use("use crate as rust_analyzer;")?;
    Ok(())
}

fn patch_slow_tests(sources: &mut PackageDir) -> Result<(), Box<dyn Error>> {
    let slow_tests = Path::new("tests/slow-tests");
    sources.edit(slow_tests.join("main.rs"), |source| {
        source
            .select(root())?
            .mount_module("mod test_support", "test_support.rs")
    })?;
    for name in ["main.rs", "ratoml.rs", "cli.rs", "flycheck.rs"] {
        sources.edit(slow_tests.join(name), |source| {
            source
                .select(root().import("skip_slow_tests"))?
                .redirect("crate::test_support::skip_slow_tests")
        })?;
    }
    sources.edit(slow_tests.join("cli.rs"), |source| {
        let ssr = item("ssr_preserves_crlf");
        source
            .select(ssr.clone().call("toolchain::command").argument("cmd"))?
            .set_value("\"rust-analyzer\"")?;
        source
            .select(ssr.call("output"))?
            .forward("crate::test_support::ssr_output", &[])
    })?;
    sources.edit(slow_tests.join("support.rs"), |source| {
        source
            .select(root().import("main_loop"))?
            .redirect("ra_ap_rust_analyzer::session::main_loop")?;
        source
            .select(item("lines_match"))?
            .rename("_original_lines_match")?;
        source
            .select(item("_original_lines_match"))?
            .set_visibility("pub(crate)")?;
        source
            .select(root())?
            .add_use("use crate::test_support::lines_match;")
    })?;
    sources.edit(slow_tests.join("ratoml.rs"), |source| {
        source
            .select(item("fixture_path"))?
            .rename("_original_fixture_path")?;
        source
            .select(root())?
            .mount_module("mod fixture_uri", "fixture_uri.rs")?;
        source
            .select(root())?
            .add_use("use self::fixture_uri::FixturePath;")
    })
}

// rust-analyzer's crates.io workflow rewrites its crate name in every Rust source file.
fn restore_rust_analyzer_source(source_dir: &Path) -> Result<(), Box<dyn Error>> {
    for entry in fs::read_dir(source_dir)? {
        let path = entry?.path();
        if path.is_dir() {
            restore_rust_analyzer_source(&path)?;
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            let source = fs::read_to_string(&path)?;
            let restored = source.replace("ra_ap_rust_analyzer", "rust_analyzer");
            if restored != source {
                fs::write(path, restored)?;
            }
        }
    }
    Ok(())
}

fn crate_git_revision(generated: &Path) -> Result<Option<String>, Box<dyn Error>> {
    let path = generated.join(".cargo_vcs_info.json");
    let source = match fs::read_to_string(path) {
        Ok(source) => source,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let info: serde_json::Value = serde_json::from_str(&source)?;
    let revision = info
        .get("git")
        .and_then(|git| git.get("sha1"))
        .and_then(serde_json::Value::as_str)
        .ok_or(".cargo_vcs_info.json does not contain git.sha1")?;
    if revision.len() != 40 || !revision.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(format!("invalid git.sha1 in .cargo_vcs_info.json: {revision}").into());
    }
    Ok(Some(revision.to_ascii_lowercase()))
}
