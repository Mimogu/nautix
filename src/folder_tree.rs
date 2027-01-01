//! Dolphin-style (`F7`) lazy hierarchical Folders Tree sidebar model.
//!
//! Rooted at `$HOME` and `/` (plus optional mounted drives), with bounded child caps
//! (`MAX_CHILDREN_PER_DIR = 500` + `"N more…"` placeholder), `is_gvfs_path` guard,
//! `expand_to_path` auto-reveal, `invalidate` / `refresh_expanded`, and a flat
//! visible row list for fast virtualized `egui` rendering.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use crate::fs_ops;

pub const DEFAULT_MAX_CHILDREN_PER_DIR: usize = 500;

/// Single node inside the lazy hierarchical directory tree.
#[derive(Clone, Debug)]
pub struct FolderTreeNode {
    pub path: PathBuf,
    pub name: String,
    pub expanded: bool,
    /// `None` = children not loaded yet; `Some(vec)` = loaded subdirectories.
    pub children: Option<Vec<FolderTreeNode>>,
    /// Number of additional subdirectories omitted beyond `max_children`.
    pub truncated_more: usize,
    /// Optimistic hint used before loading so disclosure triangles appear on unexpanded folders.
    pub has_children_hint: bool,
}

impl FolderTreeNode {
    pub fn new(name: String, path: PathBuf) -> Self {
        Self {
            path,
            name,
            expanded: false,
            children: None,
            truncated_more: 0,
            has_children_hint: true,
        }
    }

    pub fn has_children(&self) -> bool {
        match &self.children {
            Some(children) => !children.is_empty(),
            None => self.has_children_hint,
        }
    }
}

/// Flattened visible row emitted for virtualized `egui` tree rendering.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FolderTreeRow {
    pub path: PathBuf,
    pub name: String,
    pub depth: usize,
    pub is_expanded: bool,
    pub has_children: bool,
    pub is_more_placeholder: bool,
    pub remaining_count: usize,
}

/// Hierarchical lazy directory tree model for the `F7` Folders sidebar panel.
#[derive(Clone, Debug)]
pub struct FolderTreeModel {
    roots: Vec<FolderTreeNode>,
    show_hidden: bool,
    max_children: usize,
}

impl Default for FolderTreeModel {
    fn default() -> Self {
        Self::new()
    }
}

impl FolderTreeModel {
    /// Creates a new tree model rooted at `$HOME` (if available) and `/` (Unix) or drive letters (Windows).
    pub fn new() -> Self {
        let mut roots = Vec::new();
        if let Some(home) = dirs::home_dir() {
            roots.push(FolderTreeNode::new("Home".to_owned(), home));
        }
        #[cfg(unix)]
        {
            let root_path = PathBuf::from("/");
            if !roots.iter().any(|r| r.path == root_path) {
                roots.push(FolderTreeNode::new("Root (/)".to_owned(), root_path));
            }
        }
        #[cfg(windows)]
        {
            for (label, drive) in fs_ops::detect_mounts() {
                if !roots.iter().any(|r| paths_equal(&r.path, &drive)) {
                    roots.push(FolderTreeNode::new(label, drive));
                }
            }
        }
        Self {
            roots,
            show_hidden: false,
            max_children: DEFAULT_MAX_CHILDREN_PER_DIR,
        }
    }

    pub fn set_show_hidden(&mut self, show_hidden: bool) {
        if self.show_hidden != show_hidden {
            self.show_hidden = show_hidden;
            self.refresh_expanded();
        }
    }

    /// Toggles expansion of `path`, lazily loading its immediate subdirectories when expanding.
    /// Returns the new expanded state (`false` if not found or blocked by GVFS guard).
    pub fn toggle_expand(&mut self, path: &Path) -> bool {
        if fs_ops::is_gvfs_path(path) {
            return false;
        }
        let show_hidden = self.show_hidden;
        let max_children = self.max_children;
        for root in &mut self.roots {
            if let Some(node) = find_node_mut(root, path) {
                if node.expanded {
                    node.expanded = false;
                    return false;
                }
                ensure_children_loaded(node, show_hidden, max_children);
                node.expanded = true;
                return true;
            }
        }
        false
    }

    /// Auto-expands every ancestor from the most-specific matching root down to `target`
    /// so `target` becomes visible in `visible_rows()`. Skips GVFS paths.
    pub fn expand_to_path(&mut self, target: &Path) -> bool {
        if fs_ops::is_gvfs_path(target) {
            return false;
        }
        let best_root_idx = self
            .roots
            .iter()
            .enumerate()
            .filter(|(_, r)| path_starts_with(target, &r.path))
            .max_by_key(|(_, r)| r.path.as_os_str().len())
            .map(|(idx, _)| idx);

        let Some(root_idx) = best_root_idx else {
            return false;
        };

        let show_hidden = self.show_hidden;
        let max_children = self.max_children;
        let root = &mut self.roots[root_idx];

        if paths_equal(target, &root.path) {
            ensure_children_loaded(root, show_hidden, max_children);
            root.expanded = true;
            return true;
        }

        // Build ancestor chain from root down to target (inclusive).
        let mut chain: Vec<PathBuf> = Vec::new();
        let mut cur = target;
        while !paths_equal(cur, &root.path) {
            chain.push(cur.to_path_buf());
            match cur.parent() {
                Some(p) => cur = p,
                None => return false,
            }
        }
        chain.reverse();

        // Expand root and walk step-by-step down to target's parent (and target itself if desired
        // to reveal target inside its parent).
        ensure_children_loaded(root, show_hidden, max_children);
        root.expanded = true;

        let mut current_node = root;
        for (i, step_path) in chain.iter().enumerate() {
            let is_last = i + 1 == chain.len();
            ensure_children_loaded(current_node, show_hidden, max_children);
            let Some(children) = current_node.children.as_mut() else {
                return false;
            };
            let pos = if let Some(idx) = children.iter().position(|c| paths_equal(&c.path, step_path)) {
                idx
            } else if step_path.is_dir() {
                // If target was beyond `max_children` cap or hidden while show_hidden=false,
                // splice it in so the active folder is always reachable in the tree!
                let name = step_path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| step_path.to_string_lossy().into_owned());
                children.push(FolderTreeNode::new(name, step_path.clone()));
                children.len() - 1
            } else {
                return false;
            };
            current_node = &mut children[pos];
            if !is_last {
                ensure_children_loaded(current_node, show_hidden, max_children);
                current_node.expanded = true;
            }
        }
        true
    }

    /// Invalidates cached children for `path` (reloads immediately if currently expanded).
    pub fn invalidate(&mut self, path: &Path) {
        if fs_ops::is_gvfs_path(path) {
            return;
        }
        let show_hidden = self.show_hidden;
        let max_children = self.max_children;
        for root in &mut self.roots {
            if let Some(node) = find_node_mut(root, path) {
                if node.expanded {
                    reload_node_preserving_expanded(node, show_hidden, max_children);
                } else {
                    node.children = None;
                    node.truncated_more = 0;
                    node.has_children_hint = true;
                }
            }
        }
    }

    /// Refreshes every currently expanded node in the tree while preserving expanded descendants.
    pub fn refresh_expanded(&mut self) {
        let show_hidden = self.show_hidden;
        let max_children = self.max_children;
        for root in &mut self.roots {
            refresh_expanded_recursive(root, show_hidden, max_children);
        }
    }

    /// Returns the flattened list of currently visible rows `(path, name, depth, is_expanded, has_children, ...)`
    /// for fast virtualized `egui` rendering.
    pub fn visible_rows(&self) -> Vec<FolderTreeRow> {
        let mut out = Vec::new();
        for root in &self.roots {
            collect_visible_rows(root, 0, &mut out);
        }
        out
    }
}

fn paths_equal(a: &Path, b: &Path) -> bool {
    #[cfg(windows)]
    {
        let mut ca = a.components();
        let mut cb = b.components();
        loop {
            match (ca.next(), cb.next()) {
                (Some(xa), Some(xb)) => {
                    if xa.as_os_str().to_string_lossy().to_lowercase()
                        != xb.as_os_str().to_string_lossy().to_lowercase()
                    {
                        return false;
                    }
                }
                (None, None) => return true,
                _ => return false,
            }
        }
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

fn path_starts_with(child: &Path, parent: &Path) -> bool {
    #[cfg(windows)]
    {
        let mut cc = child.components();
        for pc in parent.components() {
            let Some(xc) = cc.next() else {
                return false;
            };
            if xc.as_os_str().to_string_lossy().to_lowercase()
                != pc.as_os_str().to_string_lossy().to_lowercase()
            {
                return false;
            }
        }
        true
    }
    #[cfg(not(windows))]
    {
        child.starts_with(parent)
    }
}

fn find_node_mut<'a>(node: &'a mut FolderTreeNode, target: &Path) -> Option<&'a mut FolderTreeNode> {
    if paths_equal(&node.path, target) {
        return Some(node);
    }
    if !path_starts_with(target, &node.path) {
        return None;
    }
    if let Some(children) = node.children.as_mut() {
        for child in children {
            if let Some(found) = find_node_mut(child, target) {
                return Some(found);
            }
        }
    }
    None
}

fn ensure_children_loaded(node: &mut FolderTreeNode, show_hidden: bool, max_children: usize) {
    if node.children.is_some() {
        return;
    }
    let (children, truncated_more) = read_child_dirs(&node.path, show_hidden, max_children);
    node.has_children_hint = !children.is_empty();
    node.truncated_more = truncated_more;
    node.children = Some(children);
}

fn reload_node_preserving_expanded(
    node: &mut FolderTreeNode,
    show_hidden: bool,
    max_children: usize,
) {
    let mut prev_expanded: HashSet<PathBuf> = HashSet::new();
    let mut prev_children_map: std::collections::HashMap<PathBuf, FolderTreeNode> =
        std::collections::HashMap::new();
    if let Some(old_children) = node.children.take() {
        for child in old_children {
            if child.expanded {
                prev_expanded.insert(child.path.clone());
            }
            prev_children_map.insert(child.path.clone(), child);
        }
    }

    let (mut fresh, truncated_more) = read_child_dirs(&node.path, show_hidden, max_children);
    for child in &mut fresh {
        if prev_expanded.contains(&child.path)
            && let Some(old) = prev_children_map.remove(&child.path)
        {
            child.expanded = true;
            child.children = old.children;
            child.truncated_more = old.truncated_more;
            child.has_children_hint = old.has_children_hint;
        }
    }
    node.has_children_hint = !fresh.is_empty();
    node.truncated_more = truncated_more;
    node.children = Some(fresh);
}

fn refresh_expanded_recursive(
    node: &mut FolderTreeNode,
    show_hidden: bool,
    max_children: usize,
) {
    if fs_ops::is_gvfs_path(&node.path) {
        return;
    }
    if node.expanded {
        reload_node_preserving_expanded(node, show_hidden, max_children);
        if let Some(children) = node.children.as_mut() {
            for child in children {
                if child.expanded {
                    refresh_expanded_recursive(child, show_hidden, max_children);
                }
            }
        }
    } else {
        node.children = None;
        node.truncated_more = 0;
        node.has_children_hint = true;
    }
}

fn read_child_dirs(
    parent: &Path,
    show_hidden: bool,
    max_children: usize,
) -> (Vec<FolderTreeNode>, usize) {
    if fs_ops::is_gvfs_path(parent) {
        return (Vec::new(), 0);
    }
    let Ok(rd) = fs::read_dir(parent) else {
        return (Vec::new(), 0);
    };

    let mut dirs = Vec::new();
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !show_hidden && fs_ops::is_hidden_entry(&name, None) {
            continue;
        }
        #[cfg(windows)]
        if !show_hidden && fs_ops::is_hidden_entry(&name, entry.metadata().ok().as_ref()) {
            continue;
        }
        let path = entry.path();
        if fs_ops::is_gvfs_path(&path) {
            continue;
        }
        let is_dir = match entry.file_type() {
            Ok(ft) if ft.is_dir() => true,
            Ok(ft) if ft.is_symlink() => fs::metadata(&path).is_ok_and(|m| m.is_dir()),
            _ => false,
        };
        if is_dir {
            dirs.push((name, path));
        }
    }

    dirs.sort_by(|(a, _), (b, _)| fs_ops::compare_natural_ci(a, b));
    let total = dirs.len();
    let truncated_more = total.saturating_sub(max_children);
    dirs.truncate(max_children);

    let nodes = dirs
        .into_iter()
        .map(|(name, path)| FolderTreeNode::new(name, path))
        .collect();
    (nodes, truncated_more)
}

fn collect_visible_rows(node: &FolderTreeNode, depth: usize, out: &mut Vec<FolderTreeRow>) {
    out.push(FolderTreeRow {
        path: node.path.clone(),
        name: node.name.clone(),
        depth,
        is_expanded: node.expanded,
        has_children: node.has_children(),
        is_more_placeholder: false,
        remaining_count: 0,
    });
    if node.expanded
        && let Some(ref children) = node.children
    {
        for child in children {
            collect_visible_rows(child, depth + 1, out);
        }
        if node.truncated_more > 0 {
            out.push(FolderTreeRow {
                path: node.path.clone(),
                name: format!("{} more…", node.truncated_more),
                depth: depth + 1,
                is_expanded: false,
                has_children: false,
                is_more_placeholder: true,
                remaining_count: node.truncated_more,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    impl FolderTreeModel {
        fn with_roots(roots: Vec<(String, PathBuf)>, max_children: usize) -> Self {
            let nodes = roots
                .into_iter()
                .map(|(name, path)| FolderTreeNode::new(name, path))
                .collect();
            Self {
                roots: nodes,
                show_hidden: false,
                max_children: max_children.max(1),
            }
        }

        fn add_root(&mut self, name: String, path: PathBuf) -> bool {
            if path.as_os_str().is_empty()
                || fs_ops::is_gvfs_path(&path)
                || self.roots.iter().any(|r| r.path == path)
            {
                return false;
            }
            self.roots.push(FolderTreeNode::new(name, path));
            true
        }
    }

    fn unique_temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "nautix-tree-test-{tag}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn lazy_expand_collapse_natural_sort_and_hidden_toggle() {
        let root = unique_temp_dir("basic");
        fs::create_dir_all(root.join("dir10")).unwrap();
        fs::create_dir_all(root.join("dir2")).unwrap();
        fs::create_dir_all(root.join("Alpha/Nested")).unwrap();
        fs::create_dir_all(root.join(".hidden")).unwrap();
        fs::write(root.join("file.txt"), "not a dir").unwrap();

        let mut tree = FolderTreeModel::with_roots(vec![("Test".to_owned(), root.clone())], 500);
        assert_eq!(tree.visible_rows().len(), 1);
        assert!(!tree.visible_rows()[0].is_expanded);

        // Expand root
        assert!(tree.toggle_expand(&root));
        let rows = tree.visible_rows();
        let names: Vec<&str> = rows.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, vec!["Test", "Alpha", "dir2", "dir10"]);
        assert_eq!(rows[0].depth, 0);
        assert_eq!(rows[1].depth, 1);

        // Enable hidden -> .hidden appears while preserving expanded root
        tree.set_show_hidden(true);
        let names_hidden: Vec<String> = tree.visible_rows().into_iter().map(|r| r.name).collect();
        assert!(names_hidden.iter().any(|n| n == ".hidden"));

        // Collapse root
        assert!(!tree.toggle_expand(&root));
        assert_eq!(tree.visible_rows().len(), 1);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn expand_to_path_and_invalidate_and_child_cap() {
        let root = unique_temp_dir("deep");
        let deep = root.join("a/b/c");
        fs::create_dir_all(&deep).unwrap();

        let mut tree = FolderTreeModel::with_roots(vec![("Root".to_owned(), root.clone())], 500);
        assert!(tree.expand_to_path(&deep));

        let rows = tree.visible_rows();
        assert!(rows.iter().any(|r| r.path == root && r.is_expanded));
        assert!(rows.iter().any(|r| r.path == root.join("a") && r.is_expanded));
        assert!(rows.iter().any(|r| r.path == root.join("a/b") && r.is_expanded));
        assert!(rows.iter().any(|r| r.path == deep && r.depth == 3));

        // Add sibling under a/b and invalidate
        let sibling = root.join("a/b/d_new");
        fs::create_dir(&sibling).unwrap();
        tree.invalidate(&root.join("a/b"));
        assert!(tree.visible_rows().iter().any(|r| r.path == sibling));

        // Bounded child cap emits `"N more…"` placeholder
        let many = unique_temp_dir("cap");
        for i in 0..8 {
            fs::create_dir(many.join(format!("sub_{i:02}"))).unwrap();
        }
        let mut capped = FolderTreeModel::with_roots(vec![("Many".to_owned(), many.clone())], 5);
        assert!(capped.toggle_expand(&many));
        let capped_rows = capped.visible_rows();
        assert_eq!(capped_rows.len(), 1 + 5 + 1);
        let last = capped_rows.last().unwrap();
        assert!(last.is_more_placeholder);
        assert_eq!(last.remaining_count, 3);
        assert_eq!(last.name, "3 more…");

        // GVFS guard blocks expansion/root insertion
        let gvfs = PathBuf::from("/run/user/1000/gvfs/sftp:host=example");
        assert!(!capped.add_root("Remote".to_owned(), gvfs.clone()));
        assert!(!capped.expand_to_path(&gvfs));

        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&many);
    }

    #[test]
    fn hidden_entry_helper_checks_dotfiles_and_gvfs_skipped_in_tree() {
        let root = unique_temp_dir("hidden-check");
        fs::create_dir(root.join(".dotdir")).unwrap();
        fs::create_dir(root.join("visible")).unwrap();
        assert!(fs_ops::is_hidden_entry(".dotdir", None));
        assert!(!fs_ops::is_hidden_entry("visible", None));

        let mut tree = FolderTreeModel::with_roots(vec![("Root".to_owned(), root.clone())], 50);
        assert!(tree.toggle_expand(&root));
        let names: Vec<String> = tree.visible_rows().into_iter().map(|r| r.name).collect();
        assert_eq!(names, vec!["Root", "visible"]);
        tree.set_show_hidden(true);
        let names_all: Vec<String> = tree.visible_rows().into_iter().map(|r| r.name).collect();
        assert!(names_all.iter().any(|n| n == ".dotdir"));
        let _ = fs::remove_dir_all(&root);
    }
}
