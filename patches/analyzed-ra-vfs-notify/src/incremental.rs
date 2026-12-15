use super::{Message, NotifyActor, NotifyHandle, log_notify_error, read};
use notify::Watcher;
use paths::{AbsPath, AbsPathBuf, Utf8Path};
use rayon::prelude::*;
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};
use vfs::loader::{self, Entry, LoadingProgress};

#[derive(Default)]
pub(super) struct Watches {
    roots: BTreeSet<PathBuf>,
    #[cfg(target_os = "macos")]
    targets: std::collections::BTreeMap<PathBuf, BTreeSet<PathBuf>>,
}

impl Watches {
    pub(super) fn watch(&mut self, path: &Path, install: impl FnOnce(&Path) -> bool) {
        if self.roots.contains(path) {
            return;
        }
        #[cfg(target_os = "macos")]
        {
            // FSEvents reports canonical paths even when a watch used a symlink.
            let Some(target) = log_notify_error(path.canonicalize().map_err(notify::Error::io))
            else {
                return;
            };
            if !self.targets.contains_key(&target) && !install(&target) {
                return;
            }
            self.targets
                .entry(target)
                .or_default()
                .insert(path.to_owned());
        }
        #[cfg(not(target_os = "macos"))]
        if !install(path) {
            return;
        }
        self.roots.insert(path.to_owned());
    }

    pub(super) fn paths(
        &self,
        paths: impl Iterator<Item = PathBuf>,
    ) -> impl Iterator<Item = PathBuf> {
        #[cfg(target_os = "macos")]
        {
            let mut logical = BTreeSet::new();
            for path in paths {
                for prefix in path.ancestors() {
                    if let Some(roots) = self.targets.get(prefix) {
                        if prefix == path {
                            logical.extend(roots.iter().cloned());
                        } else {
                            let suffix = path.strip_prefix(prefix).unwrap();
                            logical.extend(roots.iter().map(|root| root.join(suffix)));
                        }
                    }
                }
            }
            logical.into_iter()
        }
        #[cfg(not(target_os = "macos"))]
        paths
    }

    fn retain(&mut self, keep: impl Fn(&Path) -> bool, mut remove: impl FnMut(&Path)) {
        #[cfg(target_os = "macos")]
        {
            self.roots.retain(|path| keep(path));
            self.targets.retain(|target, roots| {
                roots.retain(|root| self.roots.contains(root));
                if roots.is_empty() {
                    remove(target);
                }
                !roots.is_empty()
            });
        }
        #[cfg(not(target_os = "macos"))]
        self.roots.retain(|path| {
            let needed = keep(path);
            if !needed {
                remove(path);
            }
            needed
        });
    }
}

#[derive(Debug)]
pub(super) struct Update {
    load: Vec<Entry>,
    watch: Vec<Entry>,
    covered: Vec<Entry>,
    existing: Vec<AbsPathBuf>,
    version: u32,
}
impl NotifyHandle {
    pub fn update(
        &self,
        load: Vec<Entry>,
        watch: Vec<Entry>,
        covered: Vec<Entry>,
        existing: Vec<AbsPathBuf>,
        version: u32,
    ) {
        self.sender
            .send(Message::Update(Update {
                load,
                watch,
                covered,
                existing,
                version,
            }))
            .unwrap();
    }
    pub fn refresh(&self, path: AbsPathBuf) {
        self.sender.send(Message::Invalidate(path)).unwrap();
    }
}

fn root(entry: &Entry) -> &AbsPath {
    match entry {
        Entry::Directories(dirs) => &dirs.include[0],
        Entry::Files(files) => &files[0],
    }
}
fn split(entry: Entry) -> Vec<Entry> {
    match entry {
        Entry::Files(files) => files.into_iter().map(|p| Entry::Files(vec![p])).collect(),
        Entry::Directories(dirs) => dirs
            .include
            .iter()
            .map(|root| {
                Entry::Directories(loader::Directories {
                    include: vec![root.clone()],
                    exclude: dirs
                        .exclude
                        .iter()
                        .filter(|p| p.starts_with(root))
                        .chain(
                            dirs.include
                                .iter()
                                .filter(|p| *p != root && p.starts_with(root)),
                        )
                        .cloned()
                        .collect(),
                    extensions: dirs.extensions.clone(),
                })
            })
            .collect(),
    }
}
fn covered(have: &[Entry], entry: &Entry, path: &AbsPath) -> bool {
    have.iter().any(|scope|match entry {
    Entry::Files(_)=>scope.contains_file(path),
    Entry::Directories(want)=> matches!(scope,Entry::Directories(old) if old.contains_dir(path) && want.extensions.iter().all(|e| old.extensions.contains(e)) && !old.exclude.iter().any(|p|p.starts_with(path) && want.contains_dir(p)))
})
}
pub(super) fn visit<'a>(
    mut original: impl FnMut(&walkdir::DirEntry) -> bool + 'a,
    visit: &'a impl Fn(&Path) -> bool,
) -> impl FnMut(&walkdir::DirEntry) -> bool + 'a {
    move |entry| original(entry) && (!entry.file_type().is_dir() || visit(entry.path()))
}

impl NotifyActor {
    pub(super) fn load_entry(
        watch: impl FnMut(&Path),
        entry: Entry,
        do_watch: bool,
        progress: impl Fn(AbsPathBuf),
    ) -> Vec<(AbsPathBuf, Option<Vec<u8>>)> {
        Self::scan(watch, entry, do_watch, progress, &|_| true, read)
    }
    pub(super) fn update(&mut self, update: Update) {
        let Update {
            load,
            watch,
            covered: mut baseline,
            existing,
            version,
        } = update;
        let previous: Vec<_> = self
            .watched_dir_entries
            .iter()
            .cloned()
            .map(Entry::Directories)
            .chain(
                self.watched_file_entries
                    .iter()
                    .cloned()
                    .map(|p| Entry::Files(vec![p])),
            )
            .filter(|s| self.installed.roots.contains(root(s).as_ref() as &Path))
            .collect();
        baseline.extend_from_slice(&previous);
        let watch: Vec<_> = watch.into_iter().flat_map(split).collect();
        if self.watcher.is_none() && !watch.is_empty() {
            self.start_watcher(&loader::Config {
                load: Vec::new(),
                watch: vec![0],
                version,
            });
        }
        self.watched_dir_entries.clear();
        self.watched_file_entries.clear();
        for entry in &watch {
            match entry {
                Entry::Files(files) => self.watched_file_entries.extend(files.iter().cloned()),
                Entry::Directories(dir) => self.watched_dir_entries.push(dir.clone()),
            };
            self.watch(root(entry).as_ref());
        }
        let keep = |path: &AbsPath| {
            watch
                .iter()
                .any(|s| root(s) == path || s.contains_file(path) || s.contains_dir(path))
        };
        self.seen_paths.retain(|p| keep(p));
        self.installed.retain(
            |path| Utf8Path::from_path(path).is_some_and(|p| keep(AbsPath::assert(p))),
            |path| {
                if let Some((watcher, _)) = &mut self.watcher {
                    log_notify_error(watcher.unwatch(path));
                }
            },
        );
        if watch.is_empty() {
            self.watcher = None;
        }
        let scans: Vec<_> = load
            .into_iter()
            .flat_map(split)
            .filter_map(|entry| {
                let path = root(&entry);
                let install = covered(&watch, &entry, path) && !covered(&previous, &entry, path);
                (install || !covered(&baseline, &entry, path)).then_some((entry, install))
            })
            .collect();
        let progress = |n_done, dir| loader::Message::Progress {
            n_total: scans.len(),
            n_done,
            dir,
            config_version: version,
        };
        self.send(progress(LoadingProgress::Started, None));
        let batches: Vec<_> = scans
            .par_iter()
            .map(|(entry, install)| {
                let mut watches = Vec::<PathBuf>::new();
                let visit = |p: &Path| {
                    Utf8Path::from_path(p).is_some_and(|p| {
                        let p = AbsPath::assert(p);
                        !covered(&baseline, entry, p) || *install && !covered(&previous, entry, p)
                    })
                };
                let files = Self::scan(
                    |p| watches.push(p.to_owned()),
                    entry.clone(),
                    *install,
                    |dir| self.send(progress(LoadingProgress::Progress(0), Some(dir))),
                    &visit,
                    |p| (!baseline.iter().any(|s| s.contains_file(p))).then(|| read(p)),
                );
                (
                    watches,
                    files
                        .into_iter()
                        .filter_map(|(p, data)| Some((p, data?)))
                        .collect::<Vec<_>>(),
                )
            })
            .collect();
        let mut seen = BTreeSet::new();
        for (i, (watches, files)) in batches.into_iter().enumerate() {
            for p in watches {
                self.watch(&p);
            }
            seen.extend(files.iter().map(|(p, _)| p.clone()));
            if !files.is_empty() {
                self.send(loader::Message::Loaded { files });
            }
            self.send(progress(LoadingProgress::Progress(i + 1), None));
        }
        let files: Vec<_> = existing
            .into_iter()
            .filter(|p| {
                !seen.contains(p)
                    && !baseline.iter().any(|s| s.contains_file(p))
                    && scans.iter().any(|(s, _)| s.contains_file(p))
            })
            .map(|p| (p, None))
            .collect();
        if !files.is_empty() {
            self.send(loader::Message::Loaded { files });
        }
        self.send(progress(LoadingProgress::Finished, None));
    }
}
