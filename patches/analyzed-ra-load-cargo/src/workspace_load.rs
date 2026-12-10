use super::*;

impl ProjectFolders {
    pub fn new(
        workspaces: &[ProjectWorkspace],
        global_excludes: &[AbsPathBuf],
        user_config_dir_path: Option<&AbsPath>,
    ) -> Self {
        Self::from_workspaces(workspaces.iter(), global_excludes, user_config_dir_path)
    }
}

pub type ProcMacroLoad = (CrateBuilderId, ProcMacroLoadResult);

#[derive(Clone, Copy, Eq, PartialEq)]
pub enum ProcMacroLoadState {
    NotYetBuilt,
    Ready,
    Disabled,
}

pub struct WorkspaceLoad {
    pub entries: Vec<vfs::loader::Entry>,
    pub graph_roots: Vec<(vfs::VfsPath, bool)>,
    pub immutable: Vec<vfs::loader::Entry>,
    pub crate_graph: CrateGraphBuilder,
    pub proc_macro_paths: ProcMacroPaths,
    pub proc_macros: Vec<ProcMacroLoad>,
    pub source_root_config: SourceRootConfig,
    pub vfs: vfs::Vfs,
    pub file_id_map: FxHashMap<FileId, FileId>,
    pub file_texts: Vec<(FileId, Option<String>)>,
    pub proc_macro_server: Option<Result<ProcMacroClient, ProcMacroLoadingError>>,
}

pub fn load_workspace_change(
    ws: ProjectWorkspace,
    extra_env: &FxHashMap<String, Option<String>>,
    load_config: &LoadCargoConfig,
    ignored_proc_macros: &[(Box<str>, Vec<Box<str>>)],
    proc_macro_server: Option<Result<ProcMacroClient, ProcMacroLoadingError>>,
    proc_macro_state: ProcMacroLoadState,
    mut allocate_file_id: impl FnMut(FileId, &VfsPath) -> FileId,
) -> anyhow::Result<WorkspaceLoad> {
    let (sender, receiver) = unbounded();
    let mut vfs = vfs::Vfs::default();
    let mut loader = {
        let loader = vfs_notify::NotifyHandle::spawn(sender);
        Box::new(loader)
    };
    let mut file_id_map = FxHashMap::default();

    tracing::debug!(?load_config, "LoadCargoConfig");
    log_proc_macro_server(&ws, &proc_macro_server);

    let mut graph_roots = Vec::new();
    let (crate_graph, proc_macro_paths) = ws.to_crate_graph(
        &mut |path: &AbsPath| {
            let contents = loader.load_sync(path);
            let path = vfs::VfsPath::from(path.to_path_buf());
            graph_roots.push((path.clone(), contents.is_some()));
            vfs.set_file_contents(path.clone(), contents);
            vfs.file_id(&path).and_then(|(file_id, excluded)| {
                (excluded == vfs::FileExcluded::No).then(|| {
                    analyzed_file_id(file_id, &path, &mut file_id_map, &mut allocate_file_id)
                })
            })
        },
        extra_env,
    );
    let proc_macros = collect_proc_macros(
        &proc_macro_server,
        proc_macro_paths.clone(),
        ignored_proc_macros,
        proc_macro_state,
        &|_| {},
    );
    let project_folders = ProjectFolders::new(std::slice::from_ref(&ws), &[], None);
    let source_root_config = project_folders.source_root_config;
    let immutable = project_folders
        .load
        .iter()
        .enumerate()
        .filter(|(i, _)| !project_folders.watch.contains(i))
        .map(|(_, entry)| entry.clone())
        .collect();
    loader.set_config(vfs::loader::Config {
        load: project_folders.load.clone(),
        watch: vec![],
        version: 0,
    });

    let mut file_texts = Vec::new();
    load_files(&mut vfs, &receiver, |vfs, file_id, text| {
        let path = vfs.file_path(file_id);
        let file_id = analyzed_file_id(file_id, path, &mut file_id_map, &mut allocate_file_id);
        file_texts.push((file_id, text));
    });
    Ok(WorkspaceLoad {
        entries: project_folders.load,
        graph_roots,
        immutable,
        crate_graph,
        proc_macro_paths,
        proc_macros,
        source_root_config,
        vfs,
        file_id_map,
        file_texts,
        proc_macro_server,
    })
}

pub fn workspace_source_root_config(workspace: &ProjectWorkspace) -> SourceRootConfig {
    ProjectFolders::new(std::slice::from_ref(workspace), &[], None).source_root_config
}

pub fn source_root_for_path(config: &SourceRootConfig, path: &VfsPath) -> Option<bool> {
    config
        .fsc
        .classify_path(path)
        .map(|index| !config.local_filesets.contains(&(index as u64)))
}

fn log_proc_macro_server(
    workspace: &ProjectWorkspace,
    proc_macro_server: &Option<Result<ProcMacroClient, ProcMacroLoadingError>>,
) {
    let manifest = workspace.manifest_or_root();
    match proc_macro_server {
        Some(Ok(server)) => {
            tracing::info!(%manifest, path=%server.server_path(), "Proc-macro server started")
        }
        Some(Err(error)) => tracing::info!(%manifest, %error, "Failed to start proc-macro server"),
        None => tracing::info!(%manifest, "No proc-macro server started"),
    }
}

pub fn collect_proc_macros(
    proc_macro_server: &Option<Result<ProcMacroClient, ProcMacroLoadingError>>,
    proc_macro_paths: ProcMacroPaths,
    ignored_proc_macros: &[(Box<str>, Vec<Box<str>>)],
    state: ProcMacroLoadState,
    progress: &dyn Fn(&AbsPath),
) -> Vec<ProcMacroLoad> {
    let server = match state {
        ProcMacroLoadState::NotYetBuilt => Err(ProcMacroLoadingError::NotYetBuilt),
        ProcMacroLoadState::Disabled => Err(ProcMacroLoadingError::Disabled),
        ProcMacroLoadState::Ready => match proc_macro_server {
            Some(Ok(server)) => Ok(server),
            Some(Err(error)) => Err(ProcMacroLoadingError::ProcMacroSrvError(
                error.to_string().into_boxed_str(),
            )),
            None => Err(ProcMacroLoadingError::ProcMacroSrvError(
                "proc-macro-srv is not running, workspace is missing a sysroot".into(),
            )),
        },
    };

    proc_macro_paths
        .into_iter()
        .map(|(crate_id, dylib)| {
            let proc_macros = dylib.map_or_else(Err, |(crate_name, path)| {
                progress(&path);
                let ignored = ignored_proc_macros
                    .iter()
                    .find_map(|(name, macros)| {
                        eq_ignore_underscore(name, &crate_name).then_some(macros)
                    })
                    .map_or(&[][..], Vec::as_slice);
                server
                    .clone()
                    .and_then(|server| load_proc_macro(server, &path, ignored))
            });
            (crate_id, proc_macros)
        })
        .collect()
}

fn eq_ignore_underscore(s1: &str, s2: &str) -> bool {
    s1.len() == s2.len()
        && s1.as_bytes().iter().zip(s2.as_bytes()).all(|(c1, c2)| {
            let c1_underscore = c1 == &b'_' || c1 == &b'-';
            let c2_underscore = c2 == &b'_' || c2 == &b'-';
            c1 == c2 || (c1_underscore && c2_underscore)
        })
}

fn analyzed_file_id(
    file_id: FileId,
    path: &VfsPath,
    file_id_map: &mut FxHashMap<FileId, FileId>,
    allocate_file_id: &mut impl FnMut(FileId, &VfsPath) -> FileId,
) -> FileId {
    *file_id_map
        .entry(file_id)
        .or_insert_with(|| allocate_file_id(file_id, path))
}
