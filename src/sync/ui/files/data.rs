use crate::sync::preview::{self, Content};
use anyhow::{Result, ensure};
use egui::Context;
use nkg_client::{
    Config, Remote,
    browser::{self, Item},
    recycle,
};
use nkg_protocol::Entry;
use std::{
    collections::BTreeSet,
    sync::{
        Arc,
        mpsc::{self, Receiver, Sender, TryRecvError},
    },
};

type Task = Box<dyn FnOnce() + Send>;

#[derive(Clone, Copy, Debug, Default, Hash, PartialEq, Eq)]
pub(super) enum Source {
    #[default]
    Local,
    Cloud,
    Trash,
}

/// Keep local browsing available even when the network is slow. Serial queues
/// also bound image decoding independently of how fast the user clicks.
pub(crate) struct Readers {
    local: Sender<Task>,
    cloud: Sender<Task>,
}

pub(super) struct Pending<T> {
    rx: Receiver<Result<T>>,
    _live: Arc<()>,
}

impl<T> Pending<T> {
    pub fn poll(&self) -> Option<Result<T>> {
        match self.rx.try_recv() {
            Ok(result) => Some(result),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(Err(anyhow::anyhow!("文件读取线程已停止"))),
        }
    }
}

impl Readers {
    pub(crate) fn new() -> std::io::Result<Self> {
        fn queue(name: &str) -> std::io::Result<Sender<Task>> {
            let (tx, rx) = mpsc::channel::<Task>();
            std::thread::Builder::new()
                .name(name.into())
                .spawn(move || {
                    for task in rx {
                        task();
                    }
                })?;
            Ok(tx)
        }
        Ok(Self {
            local: queue("files-local")?,
            cloud: queue("files-cloud")?,
        })
    }

    fn load<T: Send + 'static>(
        &self,
        ctx: &Context,
        cloud: bool,
        read: impl FnOnce() -> Result<T> + Send + 'static,
    ) -> Pending<T> {
        let (tx, rx) = mpsc::channel();
        let live = Arc::new(());
        let active = Arc::downgrade(&live);
        let ctx = ctx.clone();
        let queue = if cloud { &self.cloud } else { &self.local };
        let _ = queue.send(Box::new(move || {
            if active.strong_count() != 0 && tx.send(read()).is_ok() {
                ctx.request_repaint();
            }
        }));
        Pending { rx, _live: live }
    }

    pub(super) fn catalog(
        &self,
        ctx: &Context,
        cfg: &Config,
        source: Source,
    ) -> Pending<Vec<Node>> {
        let config = cfg.clone();
        self.load(ctx, source != Source::Local, move || {
            let items = match source {
                Source::Local => browser::local(&config)?
                    .into_iter()
                    .map(Node::Local)
                    .collect(),
                Source::Cloud | Source::Trash => {
                    let entries = Remote::new(&config)?.changes(0)?;
                    let released = if source == Source::Cloud {
                        browser::cloud_only(&config)?
                    } else {
                        Default::default()
                    };
                    cloud_tree(entries, source == Source::Trash, &released)
                }
            };
            Ok(items)
        })
    }
}

#[derive(Clone)]
pub(super) enum Node {
    Local(Item),
    Cloud { entry: Entry, released: bool },
    Folder(String),
}

impl Node {
    pub fn path(&self) -> &str {
        match self {
            Self::Local(i) => &i.path,
            Self::Cloud { entry, .. } => &entry.path,
            Self::Folder(p) => p,
        }
    }
    pub fn folder(&self) -> bool {
        matches!(self, Self::Folder(_)) || matches!(self,Self::Local(i) if i.is_dir)
    }
    pub fn size(&self) -> u64 {
        match self {
            Self::Local(i) => i.size,
            Self::Cloud { entry, .. } => entry.size,
            Self::Folder(_) => 0,
        }
    }
    pub fn time(&self) -> i64 {
        match self {
            Self::Local(i) => i.time,
            Self::Cloud { entry, .. } => entry.time,
            Self::Folder(_) => 0,
        }
    }
    pub fn filename(&self) -> &str {
        self.path().rsplit('/').next().unwrap()
    }
}

fn cloud_tree(
    entries: Vec<Entry>,
    trash: bool,
    released: &std::collections::HashSet<String>,
) -> Vec<Node> {
    let mut dirs = BTreeSet::new();
    let mut items = Vec::new();
    for entry in entries.into_iter().filter(|e| e.hash.is_none() == trash) {
        for (end, _) in entry.path.match_indices('/') {
            let dir = &entry.path[..end];
            if !dirs.contains(dir) {
                dirs.insert(dir.to_owned());
            }
        }
        items.push(Node::Cloud {
            released: released.contains(&entry.path),
            entry,
        });
    }
    items.extend(dirs.into_iter().map(Node::Folder));
    items
}

pub(super) fn relative<'a>(path: &'a str, dir: &str) -> Option<&'a str> {
    if dir.is_empty() {
        Some(path)
    } else {
        path.strip_prefix(dir)?.strip_prefix('/')
    }
}

pub(super) fn matches_filter(path: &str, dir: &str, needle: &str) -> bool {
    let Some(rel) = relative(path, dir) else {
        return false;
    };
    if needle.is_empty() {
        !rel.contains('/')
    } else {
        rel.to_lowercase().contains(needle)
    }
}

pub(crate) struct Viewer {
    pub(super) file: Node,
    pending: Option<Pending<Content>>,
    ready: Option<Result<Content>>,
}

impl Viewer {
    pub(super) fn open(file: Node, cfg: &Config, readers: &Readers, ctx: &Context) -> Self {
        if file.is_database() {
            return Self {
                file,
                pending: None,
                ready: Some(Err(anyhow::anyhow!("请用 KeePass 打开本地密码库"))),
            };
        }
        let config = cfg.clone();
        let source = file.clone();
        let pending = readers.load(ctx, matches!(&file, Node::Cloud { .. }), move || {
            let path = source.path();
            ensure!(preview::supported(path), "暂不支持此格式的内容预览");
            let image = preview::is_image(path);
            let limit = if image {
                preview::IMAGE_LIMIT
            } else {
                preview::TEXT_LIMIT
            };
            let previous;
            let content = match &source {
                Node::Cloud { entry, .. } if entry.hash.is_none() => {
                    previous = Node::Cloud {
                        entry: recycle::previous(&config, entry)?,
                        released: false,
                    };
                    &previous
                }
                _ => &source,
            };
            let size = content.size();
            if image || matches!(content, Node::Cloud { .. }) {
                ensure!(
                    size <= limit as u64,
                    "超过预览上限（{}），请在本地打开",
                    super::bytes(limit as u64)
                );
            }
            let bytes = match content {
                Node::Local(_) => browser::read_local(&config, path, limit)?,
                Node::Cloud { entry, .. } => browser::read_cloud(&config, entry, limit)?,
                Node::Folder(_) => anyhow::bail!("请先打开文件夹"),
            };
            preview::decode(path, bytes, size)
        });
        Self {
            file,
            pending: Some(pending),
            ready: None,
        }
    }

    pub(super) fn show(&mut self, ui: &mut egui::Ui) {
        if let Some(result) = self.pending.as_ref().and_then(Pending::poll) {
            self.pending = None;
            self.ready = Some(result);
        }
        match &mut self.ready {
            None => {
                ui.spinner();
            }
            Some(Ok(content)) => content.show(ui),
            Some(Err(error)) => {
                ui.add_space(14.);
                ui.label(super::muted(format!("{error:#}")));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cloud_paths_are_unique_and_tombstones_do_not_make_ghost_folders() {
        let entry = |path: &str, alive: bool| Entry {
            path: path.into(),
            hash: alive.then(|| "a".repeat(64)),
            size: 0,
            rev: 1,
            time: 0,
            device: "D".into(),
        };
        let entries = vec![
            entry("资料/图/1.png", true),
            entry("资料/图/2.jpg", true),
            entry("废弃/旧图.png", false),
        ];
        let trash = cloud_tree(entries.clone(), true, &Default::default());
        assert_eq!(
            trash.iter().map(Node::path).collect::<Vec<_>>(),
            ["废弃/旧图.png", "废弃"]
        );
        let items = cloud_tree(entries, false, &["资料/图/1.png".to_owned()].into());
        assert!(matches!(items[0], Node::Cloud { released: true, .. }));
        assert!(matches!(
            items[1],
            Node::Cloud {
                released: false,
                ..
            }
        ));
        assert_eq!(
            items
                .iter()
                .filter(|n| n.folder())
                .map(Node::path)
                .collect::<Vec<_>>(),
            ["资料", "资料/图"]
        );
        assert!(!items.iter().any(|n| n.path().starts_with("废弃")));
    }
    #[test]
    fn folder_boundaries_and_scoped_search() {
        assert!(matches_filter("图/层/One.PNG", "图", "one"));
        assert!(!matches_filter("图集/one.png", "图", "one"));
        assert!(!matches_filter("图/层/One.PNG", "图", ""));
        assert!(matches_filter("图/层", "图", ""));
        assert!(!matches_filter("图", "图", ""));
    }
}
