use super::{Node, Source, matches_filter};
use crate::model::SortOrder;
use nkg_client::FileStatus;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    time::{Duration, UNIX_EPOCH},
};

#[derive(Default)]
pub(super) struct Tree {
    children: HashMap<String, Vec<usize>>,
    pub rows: Vec<(usize, usize)>,
    pub expanded: HashSet<String>,
    pub badges: Vec<Badge>,
}

impl Tree {
    pub fn index(&mut self, items: &[Node], order: SortOrder) {
        self.children.clear();
        for (i, item) in items.iter().enumerate() {
            let parent = item.path().rsplit_once('/').map_or("", |(p, _)| p);
            if let Some(children) = self.children.get_mut(parent) {
                children.push(i);
            } else {
                self.children.insert(parent.to_owned(), vec![i]);
            }
        }
        self.sort(items, order);
    }

    pub fn sort(&mut self, items: &[Node], order: SortOrder) {
        for children in self.children.values_mut() {
            children.sort_by_cached_key(|&i| key(&items[i], order));
        }
    }

    pub fn filter(&mut self, items: &[Node], dir: &str, search: &str, order: SortOrder) {
        self.rows.clear();
        let needle = search.trim().to_lowercase();
        if !needle.is_empty() {
            self.rows.extend(
                items
                    .iter()
                    .enumerate()
                    .filter(|(_, node)| matches_filter(node.path(), dir, &needle))
                    .map(|(i, _)| (i, 0)),
            );
            self.rows
                .sort_by_cached_key(|&(i, _)| key(&items[i], order));
            return;
        }
        let Some(roots) = self.children.get(dir) else {
            return;
        };
        let mut stack = vec![roots.iter()];
        while let Some(children) = stack.last_mut() {
            let Some(&index) = children.next() else {
                stack.pop();
                continue;
            };
            self.rows.push((index, stack.len() - 1));
            let node = &items[index];
            if node.folder()
                && self.expanded.contains(node.path())
                && let Some(next) = self.children.get(node.path())
            {
                stack.push(next.iter());
            }
        }
    }

    // Keep the last verified plan distinct from the current directory listing.
    // A directory can contain pending transfers not yet visible on this side.
    pub fn annotate(
        &mut self,
        items: &[Node],
        source: Source,
        offline: bool,
        states: Option<&BTreeMap<String, FileStatus>>,
    ) {
        if !self.badges.is_empty() {
            return;
        }
        if offline || source == Source::Trash {
            self.badges.resize(
                items.len(),
                if offline {
                    Badge::ReadOnly
                } else {
                    Badge::Deleted
                },
            );
            return;
        }
        let mut folders = HashMap::new();
        for (i, node) in items.iter().enumerate() {
            let badge = if node.folder() {
                folders.insert(node.path(), i);
                Badge::Empty
            } else if matches!(node, Node::Cloud { released: true, .. }) {
                Badge::Checked(FileStatus::CloudOnly)
            } else {
                match states.and_then(|s| s.get(node.path())) {
                    Some(&status) => Badge::Checked(status),
                    None => Badge::Unknown,
                }
            };
            self.badges.push(badge);
        }
        let mut add = |path: &str, state: Badge| {
            for (end, _) in path.match_indices('/') {
                if let Some(&parent) = folders.get(&path[..end]) {
                    self.badges[parent] = self.badges[parent].merge(state);
                }
            }
        };
        if let Some(states) = states {
            for (path, &status) in states {
                add(path, Badge::Checked(status));
            }
        }
        for node in items.iter().filter(|n| !n.folder()) {
            if !states.is_some_and(|s| s.contains_key(node.path())) {
                add(
                    node.path(),
                    if matches!(node, Node::Cloud { released: true, .. }) {
                        Badge::Checked(FileStatus::CloudOnly)
                    } else {
                        Badge::Unknown
                    },
                );
            }
        }
    }
}

fn key(node: &Node, order: SortOrder) -> impl Ord + use<> {
    let modified = (order == SortOrder::Modified && node.time() > 0)
        .then(|| UNIX_EPOCH.checked_add(Duration::from_secs(node.time() as u64)))
        .flatten();
    order.key(node.filename(), node.folder(), modified)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Badge {
    Checked(FileStatus),
    Unknown,
    Empty,
    Partial,
    Pending,
    Deleted,
    ReadOnly,
}

impl Badge {
    fn merge(self, other: Self) -> Self {
        use Badge::*;
        use FileStatus::*;
        match (self, other) {
            (a, b) if a == b => a,
            (Empty, b) | (b, Empty) => b,
            (Checked(Conflict), _) | (_, Checked(Conflict)) => Checked(Conflict),
            (Pending, _) | (_, Pending) => Pending,
            (
                Checked(Upload | Download | DeleteRemote | DeleteLocal),
                Checked(Upload | Download | DeleteRemote | DeleteLocal),
            ) => Pending,
            (a @ Checked(Upload | Download | DeleteRemote | DeleteLocal), _)
            | (_, a @ Checked(Upload | Download | DeleteRemote | DeleteLocal)) => a,
            (Unknown, _) | (_, Unknown) => Unknown,
            _ => Partial,
        }
    }

    pub fn label(self) -> &'static str {
        use FileStatus::*;
        match self {
            Self::Checked(Synced) => "已同步",
            Self::Checked(Upload) => "待上传",
            Self::Checked(Download) => "待下载",
            Self::Checked(DeleteLocal) => "待删本地",
            Self::Checked(DeleteRemote) => "待删云端",
            Self::Checked(Conflict) => "有冲突",
            Self::Checked(CloudOnly) => "仅云端",
            Self::Pending => "待同步",
            Self::Unknown => "待检查",
            Self::Partial => "部分在线",
            Self::Empty => "无同步项",
            Self::Deleted => "已删除",
            Self::ReadOnly => "只读",
        }
    }

    pub fn color(self, ui: &egui::Ui) -> egui::Color32 {
        use FileStatus::*;
        let v = ui.visuals();
        match self {
            Self::Checked(Synced) => {
                if v.dark_mode {
                    egui::Color32::from_rgb(101, 206, 163)
                } else {
                    egui::Color32::from_rgb(20, 119, 81)
                }
            }
            Self::Checked(DeleteLocal | DeleteRemote | Conflict) => v.error_fg_color,
            Self::Checked(CloudOnly) | Self::Partial => v.hyperlink_color,
            Self::Checked(Upload | Download) | Self::Pending => v.warn_fg_color,
            _ => v.weak_text_color(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nkg_client::browser::Item;
    fn local(path: &str) -> Node {
        Node::Local(Item {
            path: path.into(),
            size: 1,
            is_dir: false,
            time: 0,
        })
    }

    #[test]
    fn expansion_keeps_siblings_separate_and_search_stays_scoped() {
        let items = vec![
            local("a/b/z.md"),
            Node::Folder("a".into()),
            Node::Folder("a/b".into()),
            local("abc.md"),
            local("a/x.md"),
        ];
        let mut tree = Tree::default();
        tree.index(&items, SortOrder::Name);
        tree.expanded.extend(["a".into(), "a/b".into()]);
        tree.filter(&items, "", "", SortOrder::Name);
        assert_eq!(tree.rows, [(1, 0), (2, 1), (0, 2), (4, 1), (3, 0)]);
        tree.filter(&items, "a", ".MD", SortOrder::Name);
        assert_eq!(tree.rows, [(4, 0), (0, 0)]);
    }

    #[test]
    fn folders_include_incoming_changes_and_unverified_files_never_turn_green() {
        use FileStatus::*;
        let items = vec![
            Node::Folder("a".into()),
            local("a/same"),
            local("a/new"),
            Node::Folder("ab".into()),
        ];
        let states = BTreeMap::from([
            ("a/same".into(), Synced),
            ("a/missing".into(), Download),
            ("ab/clash".into(), Conflict),
        ]);
        let mut tree = Tree::default();
        tree.annotate(&items, Source::Local, false, Some(&states));
        assert_eq!(
            tree.badges,
            [
                Badge::Checked(Download),
                Badge::Checked(Synced),
                Badge::Unknown,
                Badge::Checked(Conflict)
            ]
        );
        tree.badges.clear();
        tree.annotate(&items, Source::Local, false, None);
        assert_eq!(tree.badges[0], Badge::Unknown);
        tree.badges.clear();
        tree.annotate(&items, Source::Trash, false, Some(&states));
        assert!(tree.badges.iter().all(|v| *v == Badge::Deleted));
    }
}
