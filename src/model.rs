use egui_dock::{DockState, NodeIndex};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    fs,
    io::Write,
    path::{Path, PathBuf},
};

// A virtual reference is not a local path and carries no credentials. Only
// the active sync profile may resolve it, never a profile selected by JSON.
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, Eq)]
pub struct CloudFile {
    pub server: String,
    pub vault: String,
    pub path: String,
}

impl CloudFile {
    pub fn matches(&self, cfg: &nkg_client::Config) -> bool {
        self.server == cfg.server.trim_end_matches('/') && self.vault == cfg.vault
    }
}

#[derive(Clone, Serialize, Deserialize, Debug)]
pub enum Kind {
    Folder(Vec<Node>),
    File(Vec<PathBuf>),
    Link { path: PathBuf, directory: bool },
    Cloud(CloudFile),
}

#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct Node {
    pub id: u64,
    pub name: String,
    pub kind: Kind,
}

impl Node {
    pub fn real_paths(&self) -> Vec<PathBuf> {
        match &self.kind {
            Kind::Folder(children) => children.iter().flat_map(Node::real_paths).collect(),
            Kind::File(paths) => paths.clone(),
            Kind::Link { path, .. } => vec![path.clone()],
            Kind::Cloud(_) => Vec::new(),
        }
    }
    pub fn find(&self, id: u64) -> Option<&Node> {
        if self.id == id {
            return Some(self);
        }
        if let Kind::Folder(children) = &self.kind {
            return children.iter().find_map(|n| n.find(id));
        }
        None
    }

    pub fn find_mut(&mut self, id: u64) -> Option<&mut Node> {
        if self.id == id {
            return Some(self);
        }
        if let Kind::Folder(children) = &mut self.kind {
            return children.iter_mut().find_map(|n| n.find_mut(id));
        }
        None
    }

    pub fn remove(&mut self, id: u64) -> bool {
        self.take(id).is_some()
    }

    fn take(&mut self, id: u64) -> Option<Node> {
        if let Kind::Folder(children) = &mut self.kind {
            if let Some(index) = children.iter().position(|n| n.id == id) {
                return Some(children.remove(index));
            }
            return children.iter_mut().find_map(|n| n.take(id));
        }
        None
    }

    pub fn reparent(&mut self, id: u64, destination: u64) -> Result<(), String> {
        if id == self.id {
            return Err("不能移动工作区根节点。".into());
        }
        let source = self.find(id).ok_or("待移动的虚拟节点已不存在。")?;
        if source.find(destination).is_some() {
            return Err("不能把虚拟节点放入自身或子目录。".into());
        }
        if !matches!(
            self.find(destination).map(|n| &n.kind),
            Some(Kind::Folder(_))
        ) {
            return Err("请把虚拟节点拖到虚拟文件夹上。".into());
        }
        let node = self.take(id).ok_or("待移动的虚拟节点已不存在。")?;
        if let Some(Node {
            kind: Kind::Folder(children),
            ..
        }) = self.find_mut(destination)
        {
            children.push(node);
        }
        Ok(())
    }

    pub fn add_paths(
        &mut self,
        paths: Vec<(PathBuf, bool)>,
        next_id: &mut u64,
    ) -> Result<usize, String> {
        let mut count = 0;
        match &mut self.kind {
            Kind::Folder(children) => {
                for (path, directory) in paths {
                    if children.iter().any(
                        |n| matches!(&n.kind, Kind::Link { path: p, .. } if same_path(p, &path)),
                    ) {
                        continue;
                    }
                    children.push(Node {
                        id: *next_id,
                        name: path_name(&path),
                        kind: Kind::Link { path, directory },
                    });
                    *next_id += 1;
                    count += 1;
                }
            }
            Kind::File(targets) => {
                if paths.iter().any(|(_, directory)| *directory) {
                    return Err("虚拟文件只能映射文件；文件夹请放入虚拟文件夹。".into());
                }
                for (path, _) in paths {
                    if !targets.iter().any(|p| same_path(p, &path)) {
                        targets.push(path);
                        count += 1;
                    }
                }
            }
            Kind::Link { .. } | Kind::Cloud(_) => {
                return Err("请拖到虚拟文件夹或虚拟文件上。".into());
            }
        }
        Ok(count)
    }
}

pub fn same_path(a: &Path, b: &Path) -> bool {
    // Windows aliases are also canonicalized by the background import worker.
    a == b
}

pub fn path_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| display_path(path))
}

/// Human-readable paths only; native file operations keep the original PathBuf.
pub fn display_path(path: &Path) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    if let Some(unc) = text.strip_prefix("//?/UNC/") {
        format!("//{unc}")
    } else if let Some(drive) = text.strip_prefix("//?/")
        && drive.as_bytes().get(1..3) == Some(b":/")
    {
        drive.to_owned()
    } else {
        text
    }
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq, Debug)]
pub enum Location {
    Empty,
    Disk(PathBuf),
    Virtual(u64),
}

#[derive(Clone, Debug)]
pub struct Row {
    pub modified: Option<std::time::SystemTime>,
    pub key: String,
    pub name: String,
    pub depth: usize,
    pub target: Location,
    pub directory: bool,
    pub virtual_file: bool,
    pub detail: String,
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SortOrder {
    Type,
    #[default]
    Name,
    Modified,
}

impl SortOrder {
    pub fn label(self) -> &'static str {
        match self {
            Self::Type => "类型",
            Self::Name => "名称",
            Self::Modified => "修改日期",
        }
    }

    pub fn key(
        self,
        name: &str,
        directory: bool,
        modified: Option<std::time::SystemTime>,
    ) -> (
        bool,
        String,
        std::cmp::Reverse<Option<std::time::SystemTime>>,
        String,
    ) {
        let kind = if self == Self::Type && !directory {
            Path::new(name)
                .extension()
                .unwrap_or_default()
                .to_string_lossy()
                .to_lowercase()
        } else {
            String::new()
        };
        (
            !directory,
            kind,
            std::cmp::Reverse(if self == Self::Modified {
                modified
            } else {
                None
            }),
            name.to_lowercase(),
        )
    }

    pub fn sort_results(self, rows: &mut [Row]) {
        rows.sort_by_cached_key(|r| (self.key(&r.name, r.directory, r.modified), r.key.clone()));
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Pane {
    pub id: u64,
    pub location: Location,
    pub address: String,
    pub expanded: HashSet<String>,
    #[serde(default)]
    pub sort: SortOrder,
    #[serde(skip)]
    pub filter: String,
    #[serde(skip)]
    pub search_visible: bool,
    #[serde(skip)]
    pub search_deadline: Option<std::time::Instant>,
    #[serde(skip)]
    pub rows: Vec<Row>,
    #[serde(skip)]
    pub row_stamp: String,
    #[serde(skip)]
    pub selected: HashSet<String>,
    #[serde(skip)]
    pub pending_selection: Option<String>,
    #[serde(skip)]
    pub anchor: Option<usize>,
    #[serde(skip)]
    pub marquee: Option<crate::app::Marquee>,
    #[serde(skip)]
    pub selection_info: crate::app::SelectionInfo,
    #[serde(skip)]
    pub history: Vec<Location>,
    #[serde(skip)]
    pub forward: Vec<Location>,
}

impl Pane {
    pub fn new(id: u64, location: Location) -> Self {
        let mut pane = Self {
            id,
            location: location.clone(),
            address: String::new(),
            expanded: HashSet::new(),
            sort: SortOrder::default(),
            filter: String::new(),
            search_visible: false,
            search_deadline: None,
            rows: Vec::new(),
            row_stamp: String::new(),
            selected: HashSet::new(),
            pending_selection: None,
            anchor: None,
            marquee: None,
            selection_info: Default::default(),
            history: Vec::new(),
            forward: Vec::new(),
        };
        pane.navigate(location, false);
        pane
    }
    pub fn navigate(&mut self, location: Location, remember: bool) {
        if remember && location != self.location {
            self.history.push(self.location.clone());
            self.forward.clear();
        }
        self.address = match &location {
            Location::Disk(p) => display_path(p),
            Location::Virtual(_) | Location::Empty => String::new(),
        };
        self.location = location;
        self.selected.clear();
        self.pending_selection = None;
        self.anchor = None;
        self.marquee = None;
        self.selection_info = Default::default();
        self.row_stamp.clear();
        self.filter.clear();
        self.search_deadline = None;
    }
}

#[derive(Serialize, Deserialize)]
pub struct Workspace {
    pub version: u32,
    #[serde(default)]
    pub theme: crate::theme::Theme,
    pub root: Node,
    pub next_id: u64,
    #[serde(serialize_with = "serialize_dock")]
    pub dock: DockState<Pane>,
}

fn serialize_dock<S: serde::Serializer>(
    dock: &DockState<Pane>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    // Dock nodes contain transient Rect::NOTHING (infinite coordinates). JSON cannot
    // round-trip those numbers. Reset only layout rectangles; docking recomputes them.
    let mut value = serde_json::to_value(dock).map_err(serde::ser::Error::custom)?;
    fn reset(value: &mut serde_json::Value) {
        match value {
            serde_json::Value::Object(map) => {
                for (key, value) in map {
                    if key == "rect" || key == "viewport" {
                        *value = serde_json::to_value(eframe::egui::Rect::ZERO).unwrap();
                    } else {
                        reset(value);
                    }
                }
            }
            serde_json::Value::Array(values) => {
                for value in values {
                    reset(value);
                }
            }
            _ => {}
        }
    }
    reset(&mut value);
    value.serialize(serializer)
}

impl Default for Workspace {
    fn default() -> Self {
        let current = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("C:\\"));
        let home = std::env::var_os("USERPROFILE")
            .map(PathBuf::from)
            .unwrap_or_else(|| current.clone());
        let mut dock = DockState::new(vec![Pane::new(1, Location::Virtual(0))]);
        let [left, right] = dock.main_surface_mut().split_right(
            NodeIndex::root(),
            0.5,
            vec![Pane::new(2, Location::Disk(current.clone()))],
        );
        dock.main_surface_mut().split_below(
            left,
            0.5,
            vec![Pane::new(3, Location::Disk(home.clone()))],
        );
        dock.main_surface_mut().split_below(
            right,
            0.5,
            vec![Pane::new(4, Location::Disk(current))],
        );
        Self {
            version: 1,
            theme: crate::theme::Theme::default(),
            root: Node {
                id: 0,
                name: "虚拟工作区".into(),
                kind: Kind::Folder(vec![]),
            },
            next_id: 5,
            dock,
        }
    }
}

impl Workspace {
    pub fn pin_cloud(&mut self, file: CloudFile) -> Result<(), String> {
        nkg_protocol::validate_path(&file.path).map_err(|e| e.to_string())?;
        let Kind::Folder(children) = &mut self.root.kind else {
            return Err("工作区根目录不可用".into());
        };
        if children
            .iter()
            .any(|n| matches!(&n.kind, Kind::Cloud(other) if other == &file))
        {
            return Err("工作区顶层已有此云端引用".into());
        }
        let id = self.next_id;
        self.next_id = id.checked_add(1).ok_or("工作区编号已用尽")?;
        children.push(Node {
            id,
            name: file.path.rsplit('/').next().unwrap().to_owned(),
            kind: Kind::Cloud(file),
        });
        Ok(())
    }

    pub fn open_workspace_folder(&mut self, location: Location) -> u64 {
        let target = self.dock.focused_leaf().or_else(|| {
            self.dock
                .iter_all_tabs()
                .next()
                .map(|(path, _)| path.node_path())
        });
        if let Some(target) = target {
            self.dock.set_focused_node_and_surface(target);
            let leaf = self.dock.leaf_mut(target).expect("existing leaf");
            if let Some(index) = leaf.tabs.iter().position(|pane| pane.location == location) {
                leaf.set_active_tab(index).expect("existing tab");
                return leaf.tabs[index].id;
            }
        }
        self.new_pane(location)
    }

    pub fn new_pane(&mut self, location: Location) -> u64 {
        let pane_id = self.next_id;
        self.next_id += 1;
        self.dock.push_to_focused_leaf(Pane::new(pane_id, location));
        pane_id
    }

    pub fn import_paths(&mut self, id: u64, paths: Vec<(PathBuf, bool)>) -> Result<usize, String> {
        if id != 0 {
            return self
                .root
                .find_mut(id)
                .ok_or("虚拟节点已被移除")?
                .add_paths(paths, &mut self.next_id);
        }
        let Some((first, _)) = paths.first() else {
            return Ok(0);
        };
        let Kind::Folder(children) = &mut self.root.kind else {
            return Err("工作区根节点无效".into());
        };
        let base = path_name(first);
        let mut name = base.clone();
        let mut suffix = 2;
        while children.iter().any(|node| node.name == name) {
            name = format!("{base} ({suffix})");
            suffix += 1;
        }
        let mut group = Node {
            id: self.next_id,
            name,
            kind: Kind::Folder(vec![]),
        };
        self.next_id += 1;
        let count = group.add_paths(paths, &mut self.next_id)?;
        children.push(group);
        Ok(count)
    }

    pub fn load(path: &Path) -> Result<Self, String> {
        match fs::read(path) {
            Ok(bytes) => Self::from_bytes(&bytes),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.to_string()),
        }
    }

    fn from_bytes(bytes: &[u8]) -> Result<Self, String> {
        let value: serde_json::Value = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
        let legacy_sort = value
            .get("sort")
            .cloned()
            .map(serde_json::from_value::<SortOrder>)
            .transpose()
            .map_err(|e| e.to_string())?;
        let mut state: Self = serde_json::from_value(value).map_err(|e| e.to_string())?;
        if state.version != 1 {
            return Err("不支持的工作区版本".into());
        }
        let mut ids = HashSet::new();
        fn check(n: &Node, ids: &mut HashSet<u64>, next: u64) -> bool {
            if !ids.insert(n.id) || n.id >= next {
                return false;
            }
            match &n.kind {
                Kind::Folder(c) => c.iter().all(|n| check(n, ids, next)),
                Kind::Cloud(file) => nkg_protocol::validate_path(&file.path).is_ok(),
                _ => true,
            }
        }
        if state.root.id != 0
            || !matches!(state.root.kind, Kind::Folder(_))
            || !check(&state.root, &mut ids, state.next_id)
        {
            return Err("虚拟工作区结构无效".into());
        }
        let mut pane_ids = HashSet::new();
        if !state
            .dock
            .iter_all_tabs()
            .all(|(_, p)| p.id < state.next_id && pane_ids.insert(p.id))
        {
            return Err("面板标识无效".into());
        }
        // Refresh old saved address text without rewriting native paths or expanded IDs.
        for (_, pane) in state.dock.iter_all_tabs_mut() {
            if let Some(sort) = legacy_sort {
                pane.sort = sort;
            }
            pane.address = match &pane.location {
                Location::Disk(path) => display_path(path),
                Location::Virtual(_) | Location::Empty => String::new(),
            };
        }
        Ok(state)
    }

    pub fn restore(source: &Path, destination: &Path) -> Result<(Self, Option<PathBuf>), String> {
        // Validate before touching the current workspace; a missing source must never mean empty.
        let bytes = fs::read(source).map_err(|e| e.to_string())?;
        let restored = Self::from_bytes(&bytes)?;
        let backup = match fs::read(destination) {
            Ok(previous) => {
                let parent = destination.parent().ok_or("工作区目录无效")?;
                let mut backup = tempfile::Builder::new()
                    .prefix("workspace-before-restore-")
                    .suffix(".json")
                    .tempfile_in(parent)
                    .map_err(|e| e.to_string())?;
                backup.write_all(&previous).map_err(|e| e.to_string())?;
                backup.as_file().sync_all().map_err(|e| e.to_string())?;
                let (_, path) = backup.keep().map_err(|e| e.to_string())?;
                Some(path)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.to_string()),
        };
        restored.save(destination)?;
        Ok((restored, backup))
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        let parent = path.parent().ok_or("工作区目录无效")?;
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        let mut tmp = tempfile::NamedTempFile::new_in(parent).map_err(|e| e.to_string())?;
        serde_json::to_writer_pretty(&mut tmp, self).map_err(|e| e.to_string())?;
        tmp.flush().map_err(|e| e.to_string())?;
        tmp.as_file().sync_all().map_err(|e| e.to_string())?;
        tmp.persist(path).map_err(|e| e.to_string())?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cloud_reference_is_scoped_and_cannot_become_a_disk_operation() {
        let mut state = Workspace::default();
        let mut cfg = nkg_client::Config {
            server: "https://sync.example.org/".into(),
            token: "never-in-workspace".into(),
            ..Default::default()
        };
        let file = CloudFile {
            server: "https://sync.example.org".into(),
            vault: cfg.vault.clone(),
            path: "资料/笔记.md".into(),
        };
        assert!(file.matches(&cfg));
        cfg.vault = "other".into();
        assert!(!file.matches(&cfg));
        cfg.vault.clone_from(&file.vault);
        cfg.server = "https://other.example.org".into();
        assert!(!file.matches(&cfg));
        let id = state.next_id;
        state.pin_cloud(file.clone()).unwrap();
        assert!(state.pin_cloud(file.clone()).is_err());
        let json = serde_json::to_string(&state).unwrap();
        assert!(!json.contains(&cfg.token));
        let mut restored = Workspace::from_bytes(json.as_bytes()).unwrap();
        assert!(matches!(&restored.root.find(id).unwrap().kind, Kind::Cloud(c) if c == &file));
        assert!(restored.root.real_paths().is_empty());
        assert!(restored.root.remove(id));
        assert!(restored.root.find(id).is_none());
        assert!(
            state
                .pin_cloud(CloudFile {
                    path: "../escape".into(),
                    ..file
                })
                .is_err()
        );
    }

    #[test]
    fn empty_workspaces_are_independent_and_persist() {
        let mut state = Workspace::default();
        let before = serde_json::to_vec(&state.root).unwrap();
        let first = state.new_pane(Location::Empty);
        let second = state.new_pane(Location::Empty);
        assert_ne!(first, second);
        assert_eq!(before, serde_json::to_vec(&state.root).unwrap());
        let restored = Workspace::from_bytes(&serde_json::to_vec(&state).unwrap()).unwrap();
        for id in [first, second] {
            let pane = restored
                .dock
                .iter_all_tabs()
                .find(|(_, p)| p.id == id)
                .unwrap()
                .1;
            assert_eq!(pane.location, Location::Empty);
        }
    }
    #[test]
    fn root_import_creates_named_workspaces_and_existing_groups_accept_references() {
        let mut state = Workspace::default();
        let paths = vec![
            (PathBuf::from("C:/project"), true),
            (PathBuf::from("C:/note.txt"), false),
        ];
        assert_eq!(state.import_paths(0, paths.clone()).unwrap(), 2);
        let Kind::Folder(groups) = &state.root.kind else {
            panic!()
        };
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].name, "project");
        let id = groups[0].id;
        assert_eq!(
            groups[0].real_paths(),
            vec![PathBuf::from("C:/project"), PathBuf::from("C:/note.txt")]
        );
        assert_eq!(state.import_paths(id, paths.clone()).unwrap(), 0);
        state.import_paths(0, paths).unwrap();
        state.import_paths(0, vec![]).unwrap();
        let Kind::Folder(groups) = &state.root.kind else {
            panic!()
        };
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[1].name, "project (2)");
        let restored = Workspace::from_bytes(&serde_json::to_vec(&state).unwrap()).unwrap();
        assert_eq!(restored.root.real_paths(), state.root.real_paths());
    }

    #[test]
    fn legacy_global_sort_migrates_to_independent_panes() {
        let mut json = serde_json::to_value(Workspace::default()).unwrap();
        json["sort"] = serde_json::json!("Modified");
        let state = Workspace::from_bytes(&serde_json::to_vec(&json).unwrap()).unwrap();
        assert!(
            state
                .dock
                .iter_all_tabs()
                .all(|(_, pane)| pane.sort == SortOrder::Modified)
        );
        assert!(serde_json::to_value(state).unwrap().get("sort").is_none());
    }

    #[test]
    fn theme_roundtrip_and_legacy_workspace_default() {
        let mut workspace = Workspace::default();
        for theme in crate::theme::Theme::ALL {
            workspace.theme = theme;
            let bytes = serde_json::to_vec(&workspace).unwrap();
            assert!(Workspace::from_bytes(&bytes).unwrap().theme == theme);
        }
        let mut legacy = serde_json::to_value(&workspace).unwrap();
        legacy.as_object_mut().unwrap().remove("theme");
        assert!(
            Workspace::from_bytes(&serde_json::to_vec(&legacy).unwrap())
                .unwrap()
                .theme
                == crate::theme::Theme::default()
        );
    }

    #[test]
    fn restore_preserves_previous_workspace_and_rejects_missing_or_invalid_sources() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("backup.json");
        let destination = dir.path().join("workspace.json");
        let mut imported = Workspace::default();
        imported
            .root
            .add_paths(
                vec![(PathBuf::from("C:/项目"), true)],
                &mut imported.next_id,
            )
            .unwrap();
        imported.save(&source).unwrap();
        Workspace::default().save(&destination).unwrap();
        let previous = fs::read(&destination).unwrap();
        let (restored, backup) = Workspace::restore(&source, &destination).unwrap();
        assert_eq!(restored.root.real_paths(), vec![PathBuf::from("C:/项目")]);
        assert_eq!(fs::read(backup.unwrap()).unwrap(), previous);
        let expected = fs::read(&destination).unwrap();
        assert_eq!(
            Workspace::load(&destination).unwrap().root.real_paths(),
            restored.root.real_paths()
        );
        assert!(Workspace::restore(&dir.path().join("missing.json"), &destination).is_err());
        fs::write(&source, "invalid json").unwrap();
        assert!(Workspace::restore(&source, &destination).is_err());
        assert_eq!(fs::read(&destination).unwrap(), expected);
    }
    #[test]
    fn display_paths_hide_windows_prefixes_and_restore_old_addresses() {
        for (input, expected) in [
            (r"C:\项目\配置.json", "C:/项目/配置.json"),
            (r"\\?\C:\项目\配置.json", "C:/项目/配置.json"),
            (r"\\?\UNC\server\共享\配置.json", "//server/共享/配置.json"),
            (r"\\server\共享\配置.json", "//server/共享/配置.json"),
            (r"C:\项目/mixed\", "C:/项目/mixed/"),
            (r"\\?\C:\", "C:/"),
        ] {
            let native = PathBuf::from(input);
            assert_eq!(display_path(&native), expected);
            assert_eq!(native.as_os_str(), input);
            assert_eq!(Pane::new(1, Location::Disk(native)).address, expected);
        }
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("配置.json");
        fs::write(&path, "中文内容").unwrap();
        let native = fs::canonicalize(&path).unwrap();
        assert_eq!(
            fs::read_to_string(display_path(&native)).unwrap(),
            "中文内容"
        );
        let mut workspace = Workspace::default();
        let (_, pane) = workspace.dock.iter_all_tabs_mut().next().unwrap();
        pane.location = Location::Disk(native.clone());
        pane.address = native.display().to_string();
        let config = directory.path().join("workspace.json");
        workspace.save(&config).unwrap();
        let loaded = Workspace::load(&config).unwrap();
        let (_, pane) = loaded.dock.iter_all_tabs().next().unwrap();
        assert_eq!(pane.address, display_path(&native));
        assert_eq!(pane.location, Location::Disk(native));
    }

    #[test]
    fn virtual_links_are_non_destructive_and_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("配置.json");
        fs::write(&real, "original").unwrap();
        let mut state = Workspace::default();
        let mut mapping = Node {
            id: 5,
            name: "配置".into(),
            kind: Kind::File(vec![]),
        };
        assert!(
            mapping
                .add_paths(vec![(dir.path().into(), true)], &mut state.next_id)
                .is_err()
        );
        assert_eq!(
            mapping
                .add_paths(
                    vec![(real.clone(), false), (real.clone(), false)],
                    &mut state.next_id
                )
                .unwrap(),
            1
        );
        state.next_id = 6;
        if let Kind::Folder(c) = &mut state.root.kind {
            c.push(mapping);
        }
        let config = dir.path().join("workspace.json");
        state.save(&config).unwrap();
        let mut loaded = Workspace::load(&config).unwrap();
        assert!(
            matches!(&loaded.root.find(5).unwrap().kind, Kind::File(p) if p == &vec![real.clone()])
        );
        assert_eq!(loaded.dock.iter_all_tabs().count(), 4);
        assert!(loaded.root.remove(5));
        loaded.save(&config).unwrap();
        assert!(Workspace::load(&config).unwrap().root.find(5).is_none());
        assert_eq!(fs::read_to_string(real).unwrap(), "original");
        fs::write(&config, "broken").unwrap();
        assert!(Workspace::load(&config).is_err());
    }

    #[test]
    fn virtual_reparent_preserves_nodes_and_rejects_cycles() {
        let file = Node {
            id: 3,
            name: "shared".into(),
            kind: Kind::File(vec![PathBuf::from("C:/project/config.json")]),
        };
        let mut root = Node {
            id: 0,
            name: "root".into(),
            kind: Kind::Folder(vec![
                Node {
                    id: 1,
                    name: "A".into(),
                    kind: Kind::Folder(vec![file]),
                },
                Node {
                    id: 2,
                    name: "B".into(),
                    kind: Kind::Folder(vec![]),
                },
            ]),
        };
        root.reparent(3, 2).unwrap();
        assert!(root.find(1).unwrap().find(3).is_none());
        assert!(
            matches!(&root.find(2).unwrap().find(3).unwrap().kind, Kind::File(p) if p.len() == 1)
        );
        root.reparent(2, 1).unwrap();
        let before = serde_json::to_string(&root).unwrap();
        assert!(root.reparent(1, 2).is_err());
        assert!(root.reparent(2, 2).is_err());
        assert!(root.reparent(0, 1).is_err());
        assert!(root.reparent(2, 3).is_err());
        assert_eq!(serde_json::to_string(&root).unwrap(), before);
        root.reparent(3, 0).unwrap();
        assert!(root.find(1).unwrap().find(3).is_none());
        assert!(matches!(&root.kind, Kind::Folder(children) if children.iter().any(|n| n.id == 3)));
        assert_eq!(
            root.find(3).unwrap().real_paths(),
            vec![PathBuf::from("C:/project/config.json")]
        );
    }
}
