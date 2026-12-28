//! Independent in-memory reference model of STRATA's namespace and file bytes.
//!
//! Used by [`crate::differential`] for differential testing: the same
//! deterministic operation stream is applied to this simple `BTreeMap` model
//! and to the real on-disk `Fs`, and every result must agree. The model shares
//! no code with STRATA's allocator, journal, cache or codecs.

use std::collections::{BTreeMap, BTreeSet};

use crate::error::{Error, Result};

#[derive(Clone, Debug)]
struct ModelFile {
    data: Vec<u8>,
    nlink: u32,
}

/// Reference filesystem state. Paths are canonical (`"/"` is the root, stored
/// as `""`; child paths have no trailing slash).
#[derive(Clone, Debug, Default)]
pub struct ReferenceFs {
    dirs: BTreeSet<String>,
    /// (parent path, name) -> file id for regular-file entries.
    entries: BTreeMap<(String, String), u64>,
    files: BTreeMap<u64, ModelFile>,
    next_id: u64,
}

impl ReferenceFs {
    pub fn new() -> Self {
        let mut s = Self::default();
        s.dirs.insert(String::new());
        s
    }

    /// STRATA paths always start with `/`; canonical root is stored as `""`.
    fn norm(path: &str) -> &str {
        if path == "/" {
            ""
        } else {
            path
        }
    }

    fn parent_and_name(path: &str) -> Result<(String, String)> {
        let path = Self::norm(path);
        if path.is_empty() {
            return Err(Error::InvalidName);
        }
        let rest = path.strip_prefix('/').ok_or(Error::InvalidName)?;
        let (p, name) = match rest.rsplit_once('/') {
            Some((p, name)) => (p, name),
            None => ("", rest),
        };
        if name.is_empty() || name == "." || name == ".." || name.contains('\0') {
            return Err(Error::InvalidName);
        }
        if name.len() > 255 {
            return Err(Error::NameTooLong);
        }
        let parent = if p.is_empty() {
            String::new()
        } else {
            format!("/{p}")
        };
        Ok((parent, name.to_string()))
    }

    fn child_path(parent: &str, name: &str) -> String {
        if parent.is_empty() {
            format!("/{name}")
        } else {
            format!("{parent}/{name}")
        }
    }

    fn is_dir(&self, path: &str) -> bool {
        self.dirs.contains(Self::norm(path))
    }

    fn file_id(&self, path: &str) -> Result<u64> {
        let (parent, name) = Self::parent_and_name(path)?;
        self.entries
            .get(&(parent, name))
            .copied()
            .ok_or(Error::NotFound)
    }

    fn name_exists(&self, parent: &str, name: &str) -> bool {
        self.dirs.contains(&Self::child_path(parent, name))
            || self
                .entries
                .contains_key(&(parent.to_string(), name.to_string()))
    }

    pub fn create(&mut self, path: &str) -> Result<u64> {
        let (parent, name) = Self::parent_and_name(path)?;
        if !self.is_dir(&parent) {
            return Err(Error::NotFound);
        }
        if self.name_exists(&parent, &name) {
            return Err(Error::Exists);
        }
        let id = self.next_id;
        self.next_id += 1;
        self.files.insert(
            id,
            ModelFile {
                data: Vec::new(),
                nlink: 1,
            },
        );
        self.entries
            .insert((parent.to_string(), name.to_string()), id);
        Ok(id)
    }

    pub fn mkdir(&mut self, path: &str) -> Result<()> {
        let (parent, name) = Self::parent_and_name(path)?;
        if !self.is_dir(&parent) {
            return Err(Error::NotFound);
        }
        if self.name_exists(&parent, &name) {
            return Err(Error::Exists);
        }
        self.dirs.insert(Self::child_path(&parent, &name));
        Ok(())
    }

    pub fn unlink(&mut self, path: &str) -> Result<()> {
        let path = Self::norm(path);
        if path.is_empty() {
            return Err(Error::InvalidName);
        }
        if self.is_dir(path) {
            return Err(Error::IsDir);
        }
        let (parent, name) = Self::parent_and_name(path)?;
        let Some(id) = self.entries.remove(&(parent, name)) else {
            return Err(Error::NotFound);
        };
        let file = self.files.get_mut(&id).expect("model file");
        file.nlink -= 1;
        if file.nlink == 0 {
            self.files.remove(&id);
        }
        Ok(())
    }

    pub fn rmdir(&mut self, path: &str) -> Result<()> {
        let path = Self::norm(path);
        if path.is_empty() {
            return Err(Error::InvalidName);
        }
        if !self.is_dir(path) {
            // Path exists as a file or does not exist at all.
            let exists = self
                .entries
                .iter()
                .any(|((parent, name), _)| path == Self::child_path(parent, name));
            if exists {
                return Err(Error::NotDir);
            }
            return Err(Error::NotFound);
        }
        if self.children(path).next().is_some() {
            return Err(Error::NotEmpty);
        }
        self.dirs.remove(path);
        Ok(())
    }

    pub fn link(&mut self, existing: &str, new: &str) -> Result<()> {
        // STRATA resolves the source first.
        let existing = Self::norm(existing);
        let src_exists = existing.is_empty()
            || self.is_dir(existing)
            || self
                .entries
                .iter()
                .any(|((parent, name), _)| existing == Self::child_path(parent, name));
        if !src_exists {
            return Err(Error::NotFound);
        }
        // Then the target path.
        let (parent, name) = Self::parent_and_name(new)?;
        if !self.is_dir(&parent) {
            return Err(Error::NotFound);
        }
        // Source may not be a directory (STRATA checks this before Exists).
        if existing.is_empty() || self.is_dir(existing) {
            return Err(Error::IsDir);
        }
        if self.name_exists(&parent, &name) {
            return Err(Error::Exists);
        }
        let id = self.file_id(existing)?;
        self.files.get_mut(&id).expect("model file").nlink += 1;
        self.entries
            .insert((parent.to_string(), name.to_string()), id);
        Ok(())
    }

    pub fn write(&mut self, path: &str, offset: u64, data: &[u8]) -> Result<usize> {
        let path = Self::norm(path);
        if path.is_empty() || self.is_dir(path) {
            return Err(Error::IsDir);
        }
        let id = self.file_id(path)?;
        let file = self.files.get_mut(&id).expect("model file");
        let end = offset
            .checked_add(data.len() as u64)
            .ok_or(Error::FileTooLarge)?;
        if end > crate::inode::MAX_FILE_SIZE {
            return Err(Error::FileTooLarge);
        }
        let end = end as usize;
        if file.data.len() < end {
            file.data.resize(end, 0);
        }
        file.data[offset as usize..end].copy_from_slice(data);
        Ok(data.len())
    }

    pub fn truncate(&mut self, path: &str, size: u64) -> Result<()> {
        let path = Self::norm(path);
        if path.is_empty() || self.is_dir(path) {
            // STRATA rejects truncating directories via path.
            return Err(Error::IsDir);
        }
        let id = self.file_id(path)?;
        if size > crate::inode::MAX_FILE_SIZE {
            return Err(Error::FileTooLarge);
        }
        self.files
            .get_mut(&id)
            .expect("model file")
            .data
            .resize(size as usize, 0);
        Ok(())
    }

    pub fn read(&self, path: &str, offset: u64, len: usize) -> Result<Vec<u8>> {
        let path = Self::norm(path);
        if path.is_empty() || self.is_dir(path) {
            return Err(Error::IsDir);
        }
        let id = self.file_id(path)?;
        let data = &self.files.get(&id).expect("model file").data;
        let off = offset as usize;
        if off >= data.len() {
            return Ok(Vec::new());
        }
        let end = (off + len).min(data.len());
        Ok(data[off..end].to_vec())
    }

    /// Child names of a directory (files and subdirectories).
    pub fn children<'a>(&'a self, dir: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        let subdirs = self
            .dirs
            .iter()
            .filter(move |p| {
                !p.is_empty() && p.rsplit_once('/').map(|(parent, _)| parent) == Some(dir)
            })
            .filter_map(|p| p.rsplit_once('/').map(|(_, name)| name));
        let file_names = self
            .entries
            .keys()
            .filter(move |(parent, _)| parent == dir)
            .map(|(_, name)| name.as_str());
        subdirs.chain(file_names)
    }

    /// List directory children including `.` and `..`; error on files or
    /// missing paths, mirroring STRATA's `readdir_path`.
    pub fn readdir_names(&self, path: &str) -> Result<BTreeSet<String>> {
        let path = Self::norm(path);
        if self.is_dir(path) {
            let mut names: BTreeSet<String> = self.children(path).map(str::to_string).collect();
            names.insert(".".into());
            names.insert("..".into());
            return Ok(names);
        }
        if self
            .entries
            .iter()
            .any(|((parent, name), _)| path == Self::child_path(parent, name))
        {
            return Err(Error::NotDir);
        }
        Err(Error::NotFound)
    }

    pub fn stat(&self, path: &str) -> Result<(bool, u64, u32)> {
        let path = Self::norm(path);
        if self.is_dir(path) {
            let subdirs = self
                .dirs
                .iter()
                .filter(|p| !p.is_empty() && p.rsplit_once('/').map(|(par, _)| par) == Some(path))
                .count() as u32;
            return Ok((true, 0, 2 + subdirs));
        }
        let id = self.file_id(path)?;
        let f = self.files.get(&id).expect("model file");
        Ok((false, f.data.len() as u64, f.nlink))
    }

    /// Complete set of live file paths and their contents, for cross-checking.
    pub fn all_files(&self) -> BTreeMap<String, Vec<u8>> {
        let mut out = BTreeMap::new();
        for ((parent, name), id) in &self.entries {
            out.insert(
                Self::child_path(parent, name),
                self.files.get(id).expect("model file").data.clone(),
            );
        }
        out
    }

    pub fn all_dirs(&self) -> BTreeSet<String> {
        self.dirs.clone()
    }
}
