use r#override::{PackageDir, Result, item, root};

pub(super) fn patch(sources: &mut PackageDir) -> Result<()> {
    sources.edit("src/lib.rs", |source| {
        source.select(root())?.mount_module("mod incremental", "incremental.rs")?;
        source.select(item("Message"))?.add_variant("Update(incremental::Update)")?;
        source.select(item("NotifyActor"))?.add_field("installed: incremental::Watches")?;
        source.select(item("NotifyActor::new").record("NotifyActor"))?.add_field("installed: Default::default()")?;
        let run = item("NotifyActor::run");
        source.select(run.clone().arm("Message::Config").if_expr().has(root().binding("watcher_sender")))?
            .extract("fn start_watcher(&mut self, config: &loader::Config)", &["&config"])?;
        source.select(run.clone().arm("Message::Config").call("start_watcher"))?
            .wrap("{ self.installed = Default::default(); _ }")?;
        source.select(run.clone().arm("Event::NotifyEvent").binding("abs_paths").value().call("into_iter"))?
            .wrap("self.installed.paths(_)")?;
        source.select(run.arm("Event::Message").body().match_expr().has(root().arm("Message::Config")))?
            .add_arm("Message::Update(update) => self.update(update)")?;
        let load = item("NotifyActor::load_entry");
        source.select(load.clone().call("filter_entry").child(root().closure()))?
            .wrap("incremental::visit(_, visit)")?;
        source.select(load)?.set_signature(
            "fn scan<T>(mut watch: impl FnMut(&Path), entry: loader::Entry, do_watch: bool, send_message: impl Fn(AbsPathBuf), visit: &impl Fn(&Path) -> bool, read: impl Fn(&AbsPath) -> T) -> Vec<(AbsPathBuf, T)>",
        )?;
        source.select(item("NotifyActor::watch").call("log_notify_error"))?
            .wrap("self.installed.watch(path, |path| _.is_some())")?;
        Ok(())
    })
}
