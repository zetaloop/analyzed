use r#override::{Result, Sources, item, root};

pub(super) fn patch(sources: &mut Sources) -> Result<()> {
    sources.edit("src/lib.rs", |source| {
        source.select(root())?.mount_module("mod incremental", "incremental.rs")?;
        source.select(item("Message"))?.add_variant("Update(incremental::Update)")?;
        source.select(item("NotifyActor"))?.add_field("installed: Option<std::collections::BTreeSet<std::path::PathBuf>>")?;
        source.select(item("NotifyActor::new").record("NotifyActor"))?.add_field("installed: None")?;
        let run = item("NotifyActor::run");
        source.select(run.clone().arm("Message::Config").if_expr().has(root().binding("watcher_sender")))?
            .extract("fn start_watcher(&mut self, config: &loader::Config)", &["&config"])?;
        source.select(run.arm("Event::Message").body().match_expr().has(root().arm("Message::Config")))?
            .add_arm("Message::Update(update) => self.update(update)")?;
        let load = item("NotifyActor::load_entry");
        source.select(load.clone().call("filter_entry").child(root().closure()))?
            .wrap("incremental::visit(_, visit)")?;
        source.select(load)?.set_signature(
            "fn scan<T>(mut watch: impl FnMut(&Path), entry: loader::Entry, do_watch: bool, send_message: impl Fn(AbsPathBuf), visit: &impl Fn(&Path) -> bool, read: impl Fn(&AbsPath) -> T) -> Vec<(AbsPathBuf, T)>",
        )?;
        let watch = item("NotifyActor::watch");
        source.select(watch.clone().if_expr())?.set_condition("let Some((watcher, _)) = &mut self.watcher && self.installed.as_ref().is_none_or(|installed| !installed.contains(path))")?;
        source.select(watch.call("log_notify_error"))?.wrap("Self::record_watch(&mut self.installed, path, _)")?;
        Ok(())
    })
}
