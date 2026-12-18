use std::{
    fs::FileType,
    path::{Component, Path, PathBuf},
    sync::Arc,
};

use mlua::prelude::*;
use serde::Serialize;

use crate::vfs::{VfsTree, VirtualFile};

#[derive(Serialize)]
pub enum LuaFileType {
    #[serde(rename = "dir")]
    Directory,
    #[serde(rename = "file")]
    File,
    #[serde(rename = "other")]
    Other,
}

impl From<FileType> for LuaFileType {
    fn from(ft: FileType) -> Self {
        if ft.is_dir() {
            LuaFileType::Directory
        } else if ft.is_file() {
            LuaFileType::File
        } else {
            LuaFileType::Other
        }
    }
}

#[derive(Serialize)]
pub struct LuaFileStats {
    pub length: Option<u64>,
    #[serde(rename = "type")]
    pub kind: LuaFileType,
}

#[derive(Serialize)]
pub struct LuaDirEnt {
    pub filename: String,
    #[serde(rename = "type")]
    pub kind: LuaFileType,
}

pub trait LuaFS {
    fn stat(&mut self, path: &str) -> std::io::Result<Option<LuaFileStats>>;
    fn ls(&mut self, path: &str) -> std::io::Result<Vec<LuaDirEnt>>;
    fn read_whole(&mut self, path: &str) -> std::io::Result<Arc<Vec<u8>>>;
    fn write_whole(&mut self, path: &str, data: &[u8]) -> std::io::Result<()>;
}

impl<T: LuaFS> LuaFS for &mut T {
    fn stat(&mut self, path: &str) -> std::io::Result<Option<LuaFileStats>> {
        T::stat(self, path)
    }

    fn ls(&mut self, path: &str) -> std::io::Result<Vec<LuaDirEnt>> {
        T::ls(self, path)
    }

    fn read_whole(&mut self, path: &str) -> std::io::Result<Arc<Vec<u8>>> {
        T::read_whole(self, path)
    }

    fn write_whole(&mut self, path: &str, data: &[u8]) -> std::io::Result<()> {
        T::write_whole(self, path, data)
    }
}

fn check_path(path: &str) -> LuaResult<&str> {
    // A primitive way to disallow relative paths.
    // this is not a security feature, only to allow future modifications to how
    // a relative path might be handled.
    match path.strip_prefix('/') {
        Some(stripped) => Ok(stripped),
        None => Err(LuaError::runtime("paths must start with '/'")),
    }
}

impl LuaUserData for &mut dyn LuaFS {
    fn add_fields<F: LuaUserDataFields<Self>>(_fields: &mut F) {}
    fn add_methods<M: LuaUserDataMethods<Self>>(methods: &mut M) {
        methods.add_method_mut("stat", |lua, this, path: String| {
            this.stat(check_path(&path)?)
                .map_err(LuaError::external)
                .map(|r| lua.to_value_with(&r, mlua::SerializeOptions::new().serialize_none_to_null(false)))
        });

        methods.add_method_mut("ls", |lua, this, path: String| {
            this.ls(check_path(&path)?)
                .map_err(LuaError::external)
                .map(|r| lua.to_value(&r))
        });

        methods.add_method_mut("read", |lua, this, path: String| {
            this.read_whole(check_path(&path)?)
                .map_err(LuaError::external)
                .map(|v| lua.create_string(&*v))
        });

        methods.add_method_mut("write", |_, this, (path, content): (String, LuaString)| {
            this.write_whole(check_path(&path)?, &content.as_bytes())
                .map_err(LuaError::external)
        });
    }
}

pub struct LuaDirectoryFS(PathBuf);

impl LuaDirectoryFS {
    pub fn new(path: impl AsRef<Path>) -> std::io::Result<Self> {
        path.as_ref().canonicalize().map(Self)
    }

    fn resolve_path(&self, path: &str) -> std::io::Result<PathBuf> {
        let path = Path::new(path);
        let absolute_path = if path.is_absolute() {
            let mut new = self.0.clone();
            new.extend(
                path.components()
                    .filter(|component| !matches!(component, Component::Prefix(..) | Component::RootDir)),
            );
            new
        } else {
            self.0.join(path)
        };

        match absolute_path.canonicalize() {
            Ok(canonical) if canonical.starts_with(&self.0) => Ok(canonical),
            Ok(_) => Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "path is outside filesystem root",
            )),
            Err(e) => Err(Into::into(e)),
        }
    }

    fn resolve_path_if_exists(&self, path: &str) -> std::io::Result<Option<PathBuf>> {
        match self.resolve_path(path) {
            Ok(canonical) => Ok(Some(canonical)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }
}

impl LuaFS for LuaDirectoryFS {
    fn stat(&mut self, path: &str) -> std::io::Result<Option<LuaFileStats>> {
        match self.resolve_path_if_exists(path) {
            Ok(Some(path)) => {
                let metadata = path.metadata()?;
                let ft = metadata.file_type();
                Ok(Some(LuaFileStats {
                    kind: ft.into(),
                    length: ft.is_file().then_some(metadata.len()),
                }))
            }
            Ok(None) => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn ls(&mut self, path: &str) -> std::io::Result<Vec<LuaDirEnt>> {
        let mut result = Vec::new();

        for entry in self.resolve_path(path)?.read_dir()? {
            let entry = entry?;
            // TODO: Maybe just expose the WTF-8 with as_encoded_bytes instead?
            result.push(LuaDirEnt {
                filename: entry
                    .file_name()
                    .to_str()
                    .ok_or_else(|| {
                        // TODO: https://github.com/rust-lang/rust/pull/134076
                        std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid unicode in filename")
                    })?
                    .to_owned(),
                kind: entry.file_type()?.into(),
            })
        }

        Ok(result)
    }

    fn read_whole(&mut self, path: &str) -> std::io::Result<Arc<Vec<u8>>> {
        self.resolve_path(path).and_then(std::fs::read).map(Arc::new)
    }

    fn write_whole(&mut self, _path: &str, _data: &[u8]) -> std::io::Result<()> {
        Err(std::io::ErrorKind::ReadOnlyFilesystem.into())
    }
}

pub struct LuaVfsFS<'vfs> {
    tree: VfsTree<'vfs>,
    writable: bool,
}

impl<'vfs> LuaVfsFS<'vfs> {
    pub fn new(tree: VfsTree<'vfs>, writable: bool) -> Self {
        Self { tree, writable }
    }

    pub fn write_whole_file(&mut self, path: &str, file: VirtualFile<'vfs>) -> std::io::Result<()> {
        if self.writable {
            self.tree.write(path, file, true, true)
        } else {
            Err(std::io::ErrorKind::ReadOnlyFilesystem.into())
        }
    }
}

impl<'vfs> LuaFS for LuaVfsFS<'vfs> {
    fn stat(&mut self, path: &str) -> std::io::Result<Option<LuaFileStats>> {
        let result = self.tree.stat(path).map(|stat| match stat {
            crate::vfs::Stat::Directory => LuaFileStats {
                length: None,
                kind: LuaFileType::Directory,
            },
            crate::vfs::Stat::File(meta) => LuaFileStats {
                length: meta.length,
                kind: if meta.is_regular_file {
                    LuaFileType::File
                } else {
                    LuaFileType::Other
                },
            },
        });

        match result {
            Ok(stat) => Ok(Some(stat)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err),
        }
    }

    fn ls(&mut self, path: &str) -> std::io::Result<Vec<LuaDirEnt>> {
        self.tree.list(path).map(|iter| {
            iter.map(|ent| LuaDirEnt {
                filename: ent.name.into(),
                kind: match ent.kind {
                    crate::vfs::DirEntKind::Directory => LuaFileType::Directory,
                    crate::vfs::DirEntKind::File(_) => {
                        // ¯\_(ツ)_/¯
                        // TODO: Just remove the Other category...?
                        LuaFileType::File
                    }
                },
            })
            .collect()
        })
    }

    fn read_whole(&mut self, path: &str) -> std::io::Result<Arc<Vec<u8>>> {
        self.tree.get(path)?.read()
    }

    fn write_whole(&mut self, path: &str, data: &[u8]) -> std::io::Result<()> {
        self.write_whole_file(path, VirtualFile::from_vec(data.to_vec()))
    }
}

pub struct LuaOverlayFS<U, L> {
    upper: U,
    lower: L,
}

impl<U, L> LuaOverlayFS<U, L> {
    pub fn new(upper: U, lower: L) -> Self {
        Self { upper, lower }
    }
}

impl<U: LuaFS, L: LuaFS> LuaFS for LuaOverlayFS<U, L> {
    fn stat(&mut self, path: &str) -> std::io::Result<Option<crate::lua::io::LuaFileStats>> {
        match self.upper.stat(path) {
            Ok(Some(ok)) => Ok(Some(ok)),
            Ok(None) => self.lower.stat(path),
            Err(err) => Err(err),
        }
    }

    fn ls(&mut self, path: &str) -> std::io::Result<Vec<crate::lua::io::LuaDirEnt>> {
        let mut upper_list = match self.upper.ls(path) {
            Ok(list) => list,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(err) => return Err(err),
        };

        let mut lower_list = match self.lower.ls(path) {
            Ok(list) => list,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(err) => return Err(err),
        };

        upper_list.sort_unstable_by(|x, y| x.filename.cmp(&y.filename));
        lower_list.sort_unstable_by(|x, y| x.filename.cmp(&y.filename));

        let mut result = Vec::new();
        let mut upper_it = upper_list.into_iter().peekable();
        let mut lower_it = lower_list.into_iter().peekable();

        while let Some(next_lower) = lower_it.peek()
            && let Some(next_upper) = upper_it.peek()
        {
            match next_lower.filename.cmp(&next_upper.filename) {
                std::cmp::Ordering::Equal => {
                    _ = lower_it.next();
                }
                std::cmp::Ordering::Less => {
                    result.push(lower_it.next().unwrap());
                }
                std::cmp::Ordering::Greater => {
                    result.push(upper_it.next().unwrap());
                }
            }
        }

        result.extend(lower_it);
        result.extend(upper_it);

        Ok(result)
    }

    fn read_whole(&mut self, path: &str) -> std::io::Result<Arc<Vec<u8>>> {
        match self.upper.read_whole(path) {
            Ok(ok) => Ok(ok),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => match self.lower.read_whole(path) {
                Ok(ok) => Ok(ok),
                Err(err) => Err(err),
            },
            Err(err) => Err(err),
        }
    }

    // FIXME: this might allow some sus writes (like if pkg contains `a/b` as a file but we write `a/b/c`)
    fn write_whole(&mut self, path: &str, data: &[u8]) -> std::io::Result<()> {
        self.upper.write_whole(path, data)
    }
}
