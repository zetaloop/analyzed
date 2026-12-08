use super::*;

type Output = Vec<Result<WorkspaceBuildScripts, Arc<dyn std::error::Error + Send + Sync>>>;

struct Invocation {
    inputs: Vec<Arc<()>>,
    config: CargoConfig,
    directory: Option<AbsPathBuf>,
    load: SharedAnalyzerWorkspaceLoad<Output>,
}

#[derive(Clone, Default)]
pub(super) struct BuildScripts(Arc<Mutex<Vec<Arc<Invocation>>>>);

pub(crate) struct BuildRequest {
    scripts: BuildScripts,
    inputs: Vec<Arc<()>>,
}

impl SharedAnalyzerRuntimeWeak {
    pub(crate) fn check_inputs(
        &self,
        root: &vfs::AbsPath,
        once: bool,
        saved: bool,
    ) -> Vec<Arc<()>> {
        if saved && let Some(session) = self.session.upgrade() {
            let world = session.world.lock().unwrap();
            let inputs: Vec<_> = world
                .loaded_workspaces_in(&session.workspace_indexes)
                .filter(|ws| once || ws.workspace.workspace_root() == root)
                .map(|ws| ws.build_inputs.clone())
                .collect();
            if !inputs.is_empty() {
                return inputs;
            }
        }
        vec![Arc::new(())]
    }
}

impl SharedAnalyzerRuntime {
    pub(crate) fn build_request(
        &self,
        workspaces: &[ProjectWorkspace],
        explicit: bool,
    ) -> BuildRequest {
        let world = self.session.world.lock().unwrap();
        let inputs = workspaces
            .iter()
            .map(|workspace| {
                if !explicit
                    && let Some(loaded) = world
                        .loaded_workspaces_in(self.workspace_indexes())
                        .find(|ws| ws.workspace.eq_ignore_build_data(workspace))
                {
                    return loaded.build_inputs.clone();
                }
                Arc::new(())
            })
            .collect();
        BuildRequest {
            scripts: world.build_scripts.clone(),
            inputs,
        }
    }
}

impl BuildRequest {
    pub(crate) fn run(
        &self,
        workspaces: &[ProjectWorkspace],
        config: &CargoConfig,
        progress: &(dyn Fn(String) + Sync),
        root: &AbsPathBuf,
    ) -> Vec<anyhow::Result<WorkspaceBuildScripts>> {
        if config.run_build_script_command.is_some()
            && matches!(config.invocation_strategy, InvocationStrategy::Once)
        {
            return self.invoke(workspaces, &self.inputs, config, Some(root), progress);
        }
        workspaces
            .iter()
            .zip(&self.inputs)
            .map(|(ws, input)| {
                self.invoke(
                    std::slice::from_ref(ws),
                    std::slice::from_ref(input),
                    config,
                    None,
                    progress,
                )
                .pop()
                .unwrap()
            })
            .collect()
    }

    fn invoke(
        &self,
        workspaces: &[ProjectWorkspace],
        inputs: &[Arc<()>],
        config: &CargoConfig,
        directory: Option<&AbsPathBuf>,
        progress: &(dyn Fn(String) + Sync),
    ) -> Vec<anyhow::Result<WorkspaceBuildScripts>> {
        let mut active = self.scripts.0.lock().unwrap();
        let result = if let Some(invocation) = active
            .iter()
            .find(|i| {
                i.config == *config
                    && i.directory.as_ref() == directory
                    && i.inputs.len() == inputs.len()
                    && i.inputs.iter().zip(inputs).all(|(a, b)| Arc::ptr_eq(a, b))
            })
            .cloned()
        {
            drop(active);
            invocation
                .load
                .subscribe()
                .and_then(|receiver| match receiver {
                    Some(rx) => invocation.load.wait_with_progress(rx, progress),
                    None => invocation.load.wait(),
                })
        } else {
            let invocation = Arc::new(Invocation {
                inputs: inputs.to_vec(),
                config: config.clone(),
                directory: directory.cloned(),
                load: SharedAnalyzerWorkspaceLoad::new(),
            });
            active.push(invocation.clone());
            drop(active);
            let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let report = |s: String| {
                    invocation.load.report(s.clone());
                    progress(s);
                };
                let result = match directory {
                    Some(dir) => {
                        ProjectWorkspace::run_all_build_scripts(workspaces, config, &report, dir)
                    }
                    None => vec![workspaces[0].run_build_scripts(config, &report)],
                };
                result
                    .into_iter()
                    .map(|r| r.map_err(|e| Arc::from(e.into_boxed_dyn_error())))
                    .collect::<Output>()
            }));
            self.scripts
                .0
                .lock()
                .unwrap()
                .retain(|i| !Arc::ptr_eq(i, &invocation));
            match run {
                Ok(output) => {
                    invocation.load.finish(Ok(output));
                    invocation.load.wait()
                }
                Err(payload) => {
                    invocation
                        .load
                        .finish(Err(anyhow::anyhow!("build script worker terminated")));
                    std::panic::resume_unwind(payload)
                }
            }
        };
        match result {
            Ok(results) => results
                .into_iter()
                .map(|r| r.map_err(anyhow::Error::from))
                .collect(),
            Err(error) => workspaces
                .iter()
                .map(|_| Err(anyhow::anyhow!("{error:#}")))
                .collect(),
        }
    }
}
