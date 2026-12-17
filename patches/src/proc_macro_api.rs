use r#override::{PackageDir, Result, item, root};

pub(super) fn patch(sources: &mut PackageDir) -> Result<()> {
    sources.edit("src/pool.rs", |source| {
        source.select(item("ProcMacroServerPool").attribute("derive"))?.remove()?;
        source.select(item("ProcMacroServerPool"))?.add_attribute("#[derive(Debug)]")?;
        source.select(item("ProcMacroServerPool").field("workers"))?.set_type("std::sync::RwLock<Vec<Arc<ProcMacroServerProcess>>>")?;
        source.select(item("ProcMacroServerPool::new").record("Self").field("workers"))?.set_value("std::sync::RwLock::new(workers.into_iter().map(Arc::new).collect())")?;
        source.select(item("ProcMacroServerPool::pick_process").body())?.extract(
            "fn pick_worker(workers: &[Arc<ProcMacroServerProcess>]) -> Result<&Arc<ProcMacroServerProcess>, ServerError>", &["&self.workers.read().unwrap()"])?;
        source.select(item("pick_worker").call("iter"))?.set_value("workers.iter()")?;
        source.select(item("pick_worker").binding("best"))?.set_type("Option<&Arc<ProcMacroServerProcess>>")?;
        source.select(item("ProcMacroServerPool::pick_process"))?.set_return_type("Result<Arc<ProcMacroServerProcess>, ServerError>")?;
        source.select(item("ProcMacroServerPool::pick_process").call("pick_worker"))?.wrap("_.cloned()")?;
        source.select(item("ProcMacroServerPool::exited").body())?.set_value("{ let workers=self.workers.read().unwrap(); workers.iter().all(|w|w.exited().is_some()).then(||workers[0].exited().unwrap().clone()) }")?;
        source.select(item("ProcMacroServerPool::exited"))?.set_return_type("Option<ServerError>")?;
        let load = item("ProcMacroServerPool::load_dylib");
        source.select(load.clone())?.wrap("{ let workers = self.workers.read().unwrap().clone(); _ }")?;
        source.select(load.clone().call("split_first"))?.set_value("workers.split_first()")?;
        source.select(load.clone())?.add_parameter("pool: crate::client::workers::Pool")?;
        source.select(load.clone().record("ProcMacro").field("pool"))?.set_value("pool.clone()")?;
        source.select(load.record("ProcMacro"))?.add_field("version: self.version()")?;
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
            .select(item("ProcMacroClient"))?
            .add_field("scoped: bool")?;
        for method in ["spawn", "with_io_channels"] {
            source
                .select(item(&format!("ProcMacroClient::{method}")).record("ProcMacroClient"))?
                .add_field("scoped: false")?;
        }
        source
            .select(item("ProcMacroClient::load_dylib").call("load_dylib"))?
            .add_argument("self.handle()")?;
        source
            .select(item("ProcMacro").field("pool"))?
            .set_type("workers::Pool")?;
        source
            .select(item("ProcMacro"))?
            .add_field("pub(crate) version: u32")?;
        source
            .select(item("ProcMacro::needs_fixup_change").call("version"))?
            .set_value("self.version")?;
        source
            .select(item("ProcMacro::eq"))?
            .wrap("self.pool.as_ptr() == other.pool.as_ptr() && _")?;
        source
            .select(item("ProcMacroClient::with_io_channels").call("ProcMacroServerProcess::run"))?
            .add_argument("|key| std::env::var_os(key)")?;
        source
            .select(item("ProcMacroClient::exited"))?
            .set_return_type("Option<ServerError>")?;
        source
            .select(root())?
            .mount_module("pub(crate) mod workers", "workers.rs")
    })
}
