use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use serde::Serialize;

use crate::natural_sort::natural_compare;
use crate::pinyin_search::cached_pinyin_search_text;

#[derive(Clone, Serialize, Debug)]
pub(crate) struct FolderNode {
    path: String,
    name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    search_text: String,
    item_count: i64,
    children: Vec<FolderNode>,
}

pub(crate) fn new_folder_node(path: &str, name: &str, item_count: i64) -> FolderNode {
    FolderNode {
        path: path.to_string(),
        name: name.to_string(),
        search_text: if path.is_empty() {
            String::new()
        } else {
            cached_pinyin_search_text(name)
        },
        item_count,
        children: Vec::new(),
    }
}

pub(crate) struct FolderTreeAccumulator {
    artist: String,
    total_files: i64,
    direct_counts: HashMap<String, i64>,
    last_dir: String,
    last_folder: String,
    last_count: i64,
    has_last: bool,
}

impl FolderTreeAccumulator {
    pub(crate) fn new(artist_path: &str) -> Self {
        Self {
            artist: artist_path
                .replace('\\', "/")
                .trim_end_matches('/')
                .to_string(),
            total_files: 0,
            direct_counts: HashMap::new(),
            last_dir: String::new(),
            last_folder: String::new(),
            last_count: 0,
            has_last: false,
        }
    }

    pub(crate) fn push_path(&mut self, file_path: &str) {
        self.total_files += 1;
        let normalized_file: Cow<'_, str> = if file_path.contains('\\') {
            Cow::Owned(file_path.replace('\\', "/"))
        } else {
            Cow::Borrowed(file_path)
        };
        let file_dir = match normalized_file.rfind('/') {
            Some(index) => normalized_file[..index].trim_end_matches('/'),
            None => "",
        };
        if self.has_last && file_dir == self.last_dir {
            self.last_count += 1;
            return;
        }
        if self.has_last && !self.last_folder.is_empty() && self.last_count > 0 {
            *self
                .direct_counts
                .entry(self.last_folder.clone())
                .or_insert(0) += self.last_count;
        }
        self.has_last = true;
        self.last_dir.clear();
        self.last_dir.push_str(file_dir);
        self.last_folder = relative_folder_from_normalized(&self.artist, file_dir);
        self.last_count = 1;
    }

    pub(crate) fn finish(mut self) -> FolderNode {
        if self.has_last && !self.last_folder.is_empty() && self.last_count > 0 {
            *self.direct_counts.entry(self.last_folder).or_insert(0) += self.last_count;
        }
        let mut names: HashMap<String, String> = HashMap::new();
        let mut counts: HashMap<String, i64> = HashMap::new();
        let mut child_paths: HashMap<String, HashSet<String>> = HashMap::new();
        names.insert(String::new(), "全部文件夹".to_string());
        counts.insert(String::new(), self.total_files);
        child_paths.insert(String::new(), HashSet::new());

        for (folder, folder_count) in self.direct_counts {
            let mut current = String::new();
            for part in folder.split('/').filter(|part| !part.is_empty()) {
                let next_path = if current.is_empty() {
                    part.to_string()
                } else {
                    format!("{current}/{part}")
                };
                if let Some(existing_count) = counts.get_mut(&next_path) {
                    *existing_count += folder_count;
                } else {
                    names.insert(next_path.clone(), part.to_string());
                    child_paths.insert(next_path.clone(), HashSet::new());
                    child_paths
                        .entry(current)
                        .or_default()
                        .insert(next_path.clone());
                    counts.insert(next_path.clone(), folder_count);
                }
                current = next_path;
            }
        }

        build_folder_node("", &names, &counts, &child_paths)
    }
}

fn build_folder_node(
    path: &str,
    names: &HashMap<String, String>,
    counts: &HashMap<String, i64>,
    child_paths: &HashMap<String, HashSet<String>>,
) -> FolderNode {
    let mut children = child_paths
        .get(path)
        .map(|paths| paths.iter().cloned().collect::<Vec<_>>())
        .unwrap_or_default();
    children.sort_by(|left, right| {
        let left_name = names.get(left).map(|value| value.as_str()).unwrap_or(left);
        let right_name = names
            .get(right)
            .map(|value| value.as_str())
            .unwrap_or(right);
        natural_compare(left_name, right_name)
    });

    let name = names.get(path).cloned().unwrap_or_default();
    let search_text = if path.is_empty() {
        String::new()
    } else {
        cached_pinyin_search_text(&name)
    };
    FolderNode {
        path: path.to_string(),
        name,
        search_text,
        item_count: *counts.get(path).unwrap_or(&0),
        children: children
            .iter()
            .map(|child| build_folder_node(child, names, counts, child_paths))
            .collect(),
    }
}

pub(crate) fn normalize_folder(folder: &str) -> String {
    let trimmed = folder.trim_matches(|c| c == '/' || c == '\\');
    if trimmed.is_empty() || trimmed == "." {
        return String::new();
    }
    if !trimmed.contains('\\')
        && !trimmed.contains("//")
        && !trimmed
            .split('/')
            .any(|part| part.is_empty() || part == ".")
    {
        return trimmed.to_string();
    }
    trimmed
        .replace('\\', "/")
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect::<Vec<_>>()
        .join("/")
}

fn relative_folder_from_normalized(artist: &str, file_dir: &str) -> String {
    if file_dir == artist {
        return String::new();
    }
    if let Some(rest) = file_dir
        .strip_prefix(artist)
        .and_then(|r| r.strip_prefix('/'))
    {
        return normalize_folder(rest);
    }
    normalize_folder(file_dir.rsplit('/').next().unwrap_or(file_dir))
}
