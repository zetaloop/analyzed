use r#override::{Result, Sources, item, root};

pub(super) fn patch(sources: &mut Sources) -> Result<()> {
    sources.edit("src/pool.rs", |source| {
        source.select(item("ProcMacroServerPool").field("workers"))?.set_visibility("pub(crate)")?;
        source.select(item("ProcMacroServerPool").field("workers"))?.set_type("Arc<std::sync::RwLock<Vec<Arc<ProcMacroServerProcess>>>>")?;
        source.select(item("ProcMacroServerPool::new").record("Self").field("workers"))?.set_value("Arc::new(std::sync::RwLock::new(workers.into_iter().map(Arc::new).collect()))")?;
        source.select(item("ProcMacroServerPool::pick_process").body())?.extract(
            "fn pick_worker(workers: &[Arc<ProcMacroServerProcess>]) -> Result<&Arc<ProcMacroServerProcess>, ServerError>", &["&self.workers.read().unwrap()"])?;
        source.select(item("pick_worker").call("iter"))?.set_value("workers.iter()")?;
        source.select(item("pick_worker").binding("best"))?.set_type("Option<&Arc<ProcMacroServerProcess>>")?;
        source.select(item("ProcMacroServerPool::pick_process"))?.set_return_type("Result<Arc<ProcMacroServerProcess>, ServerError>")?;
        source.select(item("ProcMacroServerPool::pick_process").call("pick_worker"))?.wrap("_.cloned()")?;
        source.select(item("ProcMacroServerPool::exited").body())?.set_value("{ let workers=self.workers.read().unwrap(); workers.iter().all(|w|w.exited().is_some()).then(||workers[0].exited().unwrap().clone()) }")?;
        source.select(item("ProcMacroServerPool::exited"))?.set_return_type("Option<ServerError>")?;
        source.select(item("ProcMacroServerPool::load_dylib"))?.wrap("{ let workers = self.workers.read().unwrap().clone(); _ }")?;
        source.select(item("ProcMacroServerPool::load_dylib").call("split_first"))?.set_value("workers.split_first()")?;
        source.select(root())?.mount_module("mod capacity", "capacity.rs")?;
        Ok(())
    })?;
    sources.edit("src/process.rs", |source| {
        source
            .select(root())?
            .mount_module("mod environment", "environment.rs")?;
        source
            .select(item("ProcMacroServerProcess::run"))?
            .add_parameter("var: impl Fn(&str) -> Option<std::ffi::OsString>")?;
        source
            .select(item("ProcMacroServerProcess::run").call("std::env::var_os"))?
            .redirect("var")?;
        source
            .select(item("ProcMacroServerProcess::spawn").call("Self::run"))?
            .add_argument(
                "|key| environment::get(env.clone().into_iter().map(|(k,v)| (k,v.as_ref())),key)",
            )?;
        source
            .select(item("mk_child").call("std::env::var_os"))?
            .forward("environment::get", &["cmd.get_envs()"])
    })?;
    sources.edit("src/client.rs", |source| {
        source
            .select(item("ProcMacro::eq"))?
            .wrap("std::sync::Arc::ptr_eq(&self.pool.workers, &other.pool.workers) && _")?;
        source
            .select(item("ProcMacroClient::with_io_channels").call("ProcMacroServerProcess::run"))?
            .add_argument("|key| std::env::var_os(key)")?;
        source
            .select(item("ProcMacroClient::exited"))?
            .set_return_type("Option<ServerError>")?;
        source
            .select(root())?
            .mount_module("mod workers", "workers.rs")
    })
}
