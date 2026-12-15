use std::{
    any::Any,
    cell::RefCell,
    collections::btree_map::Entry,
    io::{Read, Seek},
    marker::PhantomData,
    path::Path,
    sync::Arc,
};

use zip::{
    ZipArchive,
    read::{ZipArchiveMetadata, ZipFileEntry},
    result::ZipResult,
};

use crate::vfs::path_tree::{NodeKind, PathBTree, parse_path};

pub mod path_tree;

type PhantomInvariantLifetime<'a> = PhantomData<fn(&'a ()) -> &'a ()>;

struct LeakedArray {
    base: *mut u8,
    element_dropper: fn(*mut u8),
    element_layout: std::alloc::Layout,
    len: usize,
}

struct Leaks {
    arrays: Vec<LeakedArray>,
    arcs: Vec<Arc<dyn Any>>,
}

pub struct Vfs<'vfs> {
    leaks: RefCell<Leaks>,
    _lt: PhantomInvariantLifetime<'vfs>,
}

impl<'vfs> Vfs<'vfs> {
    pub fn with_new<R>(callback: impl for<'a> FnOnce(&'a Vfs<'a>) -> R) -> R {
        let vfs = Vfs {
            leaks: RefCell::new(Leaks {
                arrays: Vec::new(),
                arcs: Vec::new(),
            }),
            _lt: PhantomData,
        };
        let static_vfs = unsafe { std::mem::transmute::<&Vfs<'_>, &'static Vfs<'_>>(&vfs) };
        callback(static_vfs)
    }

    #[allow(clippy::mut_from_ref)]
    fn leak_slice<T>(&'vfs self, value: Box<[T]>) -> &'vfs mut [T] {
        fn dropper<T>(ptr: *mut u8) {
            unsafe { std::ptr::drop_in_place(ptr.cast::<T>()) }
        }

        let len = value.len();
        let ptr = Box::into_raw(value);
        unsafe {
            self.leaks.borrow_mut().arrays.push(LeakedArray {
                base: ptr.cast(),
                element_dropper: dropper::<T>,
                element_layout: std::alloc::Layout::new::<T>(),
                len,
            });
            ptr.as_mut_unchecked()
        }
    }

    #[allow(clippy::mut_from_ref)]
    fn leak_box<T>(&'vfs self, value: Box<T>) -> &'vfs mut T {
        unsafe {
            self.leak_slice(Box::from_raw(Box::into_raw(value) as *mut [T; 1]))
                .get_unchecked_mut(0)
        }
    }

    fn leak_arc<T: Any>(&'vfs self, value: Arc<T>) -> &'vfs T {
        let ptr = Arc::as_ptr(&value);
        let erased_arc = value as Arc<dyn Any>;
        unsafe {
            self.leaks.borrow_mut().arcs.push(erased_arc);
            ptr.as_ref_unchecked()
        }
    }
}

impl<'vfs> Drop for Vfs<'vfs> {
    fn drop(&mut self) {
        let leaks = self.leaks.get_mut();
        for array in leaks.arrays.drain(..) {
            unsafe {
                let (array_layout, stride) = array.element_layout.repeat(array.len).unwrap_unchecked();
                for i in 0..array.len {
                    (array.element_dropper)(array.base.byte_add(i.unchecked_mul(stride)));
                }
                std::alloc::dealloc(array.base, array_layout);
            }
        }
    }
}

#[derive(Clone)]
enum VirtualFileInner<'vfs> {
    /// File is taken from an archive.
    ArchiveMember {
        archive: &'vfs RefCell<dyn VfsArchiveDyn + 'vfs>,
        file_index: usize,
    },
    /// File is taken from a filesystem path (like a file in an unzipped mod).
    Path { path: Arc<Path> },
    /// File is stored in memory.
    Memory { content: Arc<Vec<u8>> },
}

#[repr(transparent)]
#[derive(Clone)]
pub struct VirtualFile<'vfs>(VirtualFileInner<'vfs>, PhantomInvariantLifetime<'vfs>);

impl std::fmt::Debug for VirtualFile<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "VirtualFile<")?;
        match &self.0 {
            VirtualFileInner::ArchiveMember { archive, file_index } => {
                let archive = archive.borrow();
                write!(
                    f,
                    "member of {} archive {:?} ",
                    archive.archive_type_name(),
                    archive.archive_name(),
                )?;
                if let Ok(name) = archive.name_of(*file_index) {
                    write!(f, "at {:?}", name)?;
                } else {
                    write!(f, "at index {}", file_index)?;
                }
            }
            VirtualFileInner::Path { path } => write!(f, "path {path:?}")?,
            VirtualFileInner::Memory { content } => write!(f, "memory {}B", content.len())?,
        }
        write!(f, ">")
    }
}

pub struct VirtualFileMetadata {
    pub length: Option<u64>,
    pub is_regular_file: bool,
}

impl<'vfs> VirtualFile<'vfs> {
    pub fn metadata(&self) -> std::io::Result<VirtualFileMetadata> {
        Ok(match &self.0 {
            &VirtualFileInner::ArchiveMember { archive, file_index } => {
                let length = archive.borrow_mut().size(file_index)?;
                VirtualFileMetadata {
                    length: Some(length),
                    is_regular_file: true,
                }
            }
            VirtualFileInner::Path { path } => {
                let metadata = path.metadata()?;
                let is_regular_file = metadata.is_file();
                VirtualFileMetadata {
                    length: is_regular_file.then_some(metadata.len()),
                    is_regular_file,
                }
            }
            VirtualFileInner::Memory { content } => VirtualFileMetadata {
                length: Some(content.len() as u64),
                is_regular_file: true,
            },
        })
    }

    pub fn read(&self) -> std::io::Result<Arc<Vec<u8>>> {
        Ok(match &self.0 {
            &VirtualFileInner::ArchiveMember { archive, file_index } => {
                let mut buffer = Vec::new();
                archive.borrow_mut().read(file_index, &mut buffer)?;
                Arc::new(buffer)
            }
            VirtualFileInner::Path { path } => Arc::new(std::fs::read(path)?),
            VirtualFileInner::Memory { content } => content.clone(),
        })
    }

    pub fn with_read<R, E: From<std::io::Error>>(
        &self,
        mut fun: impl FnMut(&mut dyn Read) -> Result<R, E>,
    ) -> Result<R, E> {
        match &self.0 {
            &VirtualFileInner::ArchiveMember { archive, file_index } => {
                let mut result = None;
                archive.borrow_mut().with_read(file_index, &mut |reader| {
                    result = Some(fun(reader));
                })?;
                result.unwrap()
            }
            VirtualFileInner::Path { path } => fun(&mut std::fs::File::open(path)?),
            VirtualFileInner::Memory { content } => fun(&mut std::io::Cursor::new(content as &[u8])),
        }
    }
}

trait VfsArchiveDyn {
    fn archive_type_name(&self) -> &'static str;
    fn archive_name(&self) -> &str;

    fn size(&self, index: usize) -> std::io::Result<u64>;
    fn name_of(&self, index: usize) -> std::io::Result<String>;
    fn with_read(&mut self, index: usize, fun: &mut dyn FnMut(&mut dyn Read)) -> std::io::Result<()>;
    fn read(&mut self, index: usize, buffer: &mut Vec<u8>) -> std::io::Result<()>;
}

struct VfsZipArchiveImpl<S: Read + Seek> {
    name: String,
    inner: ZipArchive<S>,
}

impl<S: Read + Seek> VfsArchiveDyn for VfsZipArchiveImpl<S> {
    fn archive_type_name(&self) -> &'static str {
        "Zip"
    }

    fn archive_name(&self) -> &str {
        &self.name
    }

    fn size(&self, index: usize) -> std::io::Result<u64> {
        Ok(self.inner.metadata().entry(index)?.size())
    }

    fn name_of(&self, index: usize) -> std::io::Result<String> {
        Ok(self.inner.metadata().entry(index)?.name()?.into_owned())
    }

    fn with_read(&mut self, index: usize, fun: &mut dyn FnMut(&mut dyn Read)) -> std::io::Result<()> {
        let mut file = self.inner.by_index(index)?;

        fun(&mut file);

        Ok(())
    }

    fn read(&mut self, index: usize, buffer: &mut Vec<u8>) -> std::io::Result<()> {
        let mut file = self.inner.by_index(index)?;

        file.read_to_end(buffer)?;

        Ok(())
    }
}

pub struct VfsZipArchive<'vfs> {
    metadata: &'vfs ZipArchiveMetadata,
    archive: &'vfs RefCell<dyn VfsArchiveDyn + 'vfs>,
}

impl<'vfs> VfsZipArchive<'vfs> {
    pub fn adopt<S: Read + Seek + 'static>(vfs: &'vfs Vfs<'vfs>, zip_archive: ZipArchive<S>, name: String) -> Self {
        let metadata = vfs.leak_arc(zip_archive.metadata());
        let archive = &*vfs.leak_box(Box::new(RefCell::new(VfsZipArchiveImpl {
            name,
            inner: zip_archive,
        })));

        VfsZipArchive { metadata, archive }
    }

    pub fn files(&self) -> impl ExactSizeIterator<Item = ZipResult<(ZipFileEntry<'vfs>, VirtualFile<'vfs>)>> {
        (0..self.metadata.len()).map(move |file_index| {
            let entry = self.metadata.entry(file_index)?;
            let vfile = VirtualFile(
                VirtualFileInner::ArchiveMember {
                    archive: self.archive,
                    file_index,
                },
                PhantomData,
            );

            Ok((entry, vfile))
        })
    }
}

struct PkgEntryMetadata {
    name: Box<str>,
    size: u64,
}

struct VfsPkgArchiveImpl<'vfs, S: Read + Seek> {
    name: String,
    inner: silpkg::sync::Pkg<S>,
    metadata: &'vfs [PkgEntryMetadata],
}

impl<'vfs, S: Read + Seek> VfsArchiveDyn for VfsPkgArchiveImpl<'vfs, S> {
    fn archive_type_name(&self) -> &'static str {
        "PKG"
    }

    fn archive_name(&self) -> &str {
        &self.name
    }

    fn size(&self, index: usize) -> std::io::Result<u64> {
        Ok(self.metadata[index].size)
    }

    fn name_of(&self, index: usize) -> std::io::Result<String> {
        Ok(self.metadata[index].name.clone().into_string())
    }

    fn with_read(&mut self, index: usize, fun: &mut dyn FnMut(&mut dyn Read)) -> std::io::Result<()> {
        let mut file = self.inner.open(&self.metadata[index].name)?;

        fun(&mut file);

        Ok(())
    }

    fn read(&mut self, index: usize, buffer: &mut Vec<u8>) -> std::io::Result<()> {
        let mut file = self.inner.open(&self.metadata[index].name)?;

        file.read_to_end(buffer)?;

        Ok(())
    }
}

pub struct PkgFileEntry<'vfs>(&'vfs PkgEntryMetadata);

impl<'vfs> PkgFileEntry<'vfs> {
    pub fn name(&self) -> &'vfs str {
        &self.0.name
    }
}

pub struct VfsPkgArchive<'vfs> {
    metadata: &'vfs [PkgEntryMetadata],
    archive: &'vfs RefCell<dyn VfsArchiveDyn + 'vfs>,
}

impl<'vfs> VfsPkgArchive<'vfs> {
    pub fn adopt<S: Read + Seek + 'static>(
        vfs: &'vfs Vfs<'vfs>,
        pkg_archive: silpkg::sync::Pkg<S>,
        name: String,
    ) -> Self {
        let metadata = &*vfs.leak_slice(
            pkg_archive
                .paths()
                .map(|path| PkgEntryMetadata {
                    name: path.as_str().into(),
                    size: u64::from(pkg_archive.metadata(path).unwrap().uncompressed_size),
                })
                .collect::<Box<[_]>>(),
        );
        let archive = &*vfs.leak_box(Box::new(RefCell::new(VfsPkgArchiveImpl {
            name,
            inner: pkg_archive,
            metadata,
        })));

        Self { metadata, archive }
    }

    pub fn files(&self) -> impl ExactSizeIterator<Item = (PkgFileEntry<'vfs>, VirtualFile<'vfs>)> {
        (0..self.metadata.len()).map(move |file_index| {
            let entry = PkgFileEntry(&self.metadata[file_index]);
            let vfile = VirtualFile(
                VirtualFileInner::ArchiveMember {
                    archive: self.archive,
                    file_index,
                },
                PhantomData,
            );

            (entry, vfile)
        })
    }
}

impl<'vfs> VirtualFile<'vfs> {
    pub fn from_path(path: impl Into<Arc<Path>>) -> Self {
        Self(VirtualFileInner::Path { path: path.into() }, PhantomData)
    }

    pub fn from_vec(memory: Vec<u8>) -> Self {
        Self(
            VirtualFileInner::Memory {
                content: Arc::new(memory),
            },
            PhantomData,
        )
    }
}

pub struct VfsTree<'vfs> {
    paths: PathBTree<VirtualFile<'vfs>>,
    _lt: PhantomInvariantLifetime<'vfs>,
}

pub enum Stat {
    Directory,
    File(VirtualFileMetadata),
}

#[derive(Debug)]
pub struct DirEnt<'a, 'vfs> {
    pub name: &'a str,
    pub kind: DirEntKind<'a, 'vfs>,
}

#[derive(Debug)]
pub enum DirEntKind<'a, 'vfs> {
    Directory,
    File(#[expect(dead_code)] &'a VirtualFile<'vfs>),
}

impl<'vfs> VfsTree<'vfs> {
    pub fn empty() -> Self {
        Self {
            paths: PathBTree::new(),
            _lt: PhantomData,
        }
    }

    pub fn stat(&mut self, path: &str) -> std::io::Result<Stat> {
        let components = parse_path(path)?;
        let kind = self.paths.get(&components)?;
        match kind {
            NodeKind::Directory(_) => Ok(Stat::Directory),
            NodeKind::File(file) => file.metadata().map(Stat::File),
        }
    }

    pub fn list<'a>(&'a self, path: &str) -> std::io::Result<impl Iterator<Item = DirEnt<'a, 'vfs>> + use<'a, 'vfs>> {
        let components = parse_path(path)?;
        let dir = self.paths.traverse_to_dir(&components)?;

        Ok(self.paths.list(dir).map(|((_, name), kind)| DirEnt {
            name,
            kind: match kind {
                NodeKind::File(file) => DirEntKind::File(file),
                NodeKind::Directory(_) => DirEntKind::Directory,
            },
        }))
    }

    pub fn get<'a>(&'a self, path: &'a str) -> std::io::Result<&'a VirtualFile<'vfs>> {
        let components = parse_path(path)?;
        let kind = self.paths.get(&components)?;
        match kind {
            NodeKind::Directory(_) => Err(std::io::ErrorKind::IsADirectory.into()),
            NodeKind::File(file) => Ok(file),
        }
    }

    pub fn write(
        &mut self,
        path: &str,
        other: VirtualFile<'vfs>,
        create_dirs: bool,
        overwrite: bool,
    ) -> std::io::Result<()> {
        match self.paths.traverse_to_file(path, create_dirs)? {
            Entry::Vacant(entry) => {
                _ = entry.insert(NodeKind::File(VirtualFile(other.0.clone(), PhantomData)));
                Ok(())
            }
            Entry::Occupied(mut entry) => {
                if overwrite {
                    match entry.get_mut() {
                        NodeKind::File(file) => {
                            *file = VirtualFile(other.0.clone(), PhantomData);
                            Ok(())
                        }
                        NodeKind::Directory(_) => Err(std::io::ErrorKind::IsADirectory.into()),
                    }
                } else {
                    Err(std::io::ErrorKind::AlreadyExists.into())
                }
            }
        }
    }
}

#[cfg(test)]
mod test {
    use std::{assert_matches, io::Write};

    use zip::{ZipWriter, write::FileOptions};

    use super::*;

    #[test]
    fn zip() {
        let mut writer1 = ZipWriter::new(std::io::Cursor::new(Vec::new()));
        writer1.start_file("a", FileOptions::<()>::default()).unwrap();
        writer1.write_all(b"abc").unwrap();
        writer1.start_file("b/first", FileOptions::<()>::default()).unwrap();
        writer1.start_file("b/second", FileOptions::<()>::default()).unwrap();
        writer1.write_all(b"2").unwrap();
        writer1.start_file("flattened/c", FileOptions::<()>::default()).unwrap();
        writer1
            .start_file("flattened/filtered/d", FileOptions::<()>::default())
            .unwrap();
        writer1.start_file("flattened/e", FileOptions::<()>::default()).unwrap();
        writer1.start_file("b/third", FileOptions::<()>::default()).unwrap();
        let archive1 = writer1.finish_into_readable().unwrap();

        Vfs::with_new(|vfs| {
            let mut tree = VfsTree::empty();

            for result in VfsZipArchive::adopt(vfs, archive1, String::new()).files() {
                let (entry, vfile) = result.unwrap();

                let Ok(name) = entry.name() else {
                    continue;
                };

                if name.contains("filtered") {
                    continue;
                }

                tree.write(name.trim_prefix("flattened/"), vfile, true, false).unwrap();
            }

            check_tree(tree);
        })
    }

    #[test]
    fn pkg() {
        let mut archive1 = silpkg::sync::Pkg::create(std::io::Cursor::new(Vec::new())).unwrap();
        archive1
            .insert("a".into(), silpkg::Flags::default())
            .unwrap()
            .write_all(b"abc")
            .unwrap();
        archive1.insert("b/first".into(), silpkg::Flags::default()).unwrap();
        archive1
            .insert("b/second".into(), silpkg::Flags::default())
            .unwrap()
            .write_all(b"2")
            .unwrap();
        archive1.insert("flattened/c".into(), silpkg::Flags::default()).unwrap();
        archive1
            .insert("flattened/filtered/d".into(), silpkg::Flags::default())
            .unwrap();
        archive1.insert("flattened/e".into(), silpkg::Flags::default()).unwrap();
        archive1.insert("b/third".into(), silpkg::Flags::default()).unwrap();

        Vfs::with_new(|vfs| {
            let mut tree = VfsTree::empty();

            for (entry, vfile) in VfsPkgArchive::adopt(vfs, archive1, String::new()).files() {
                let name = entry.name();
                if name.contains("filtered") {
                    continue;
                }

                tree.write(name.trim_prefix("flattened/"), vfile, true, false).unwrap();
            }

            check_tree(tree);
        })
    }

    fn check_tree<'vfs>(tree: VfsTree<'vfs>) {
        assert_eq!(tree.get("a").unwrap().read().unwrap().as_slice(), b"abc");
        assert_matches!(
            tree.list("/").unwrap().collect::<Vec<_>>().as_slice(),
            [
                DirEnt {
                    name: "a",
                    kind: DirEntKind::File(_)
                },
                DirEnt {
                    name: "b",
                    kind: DirEntKind::Directory,
                },
                DirEnt {
                    name: "c",
                    kind: DirEntKind::File(_)
                },
                DirEnt {
                    name: "e",
                    kind: DirEntKind::File(_)
                },
            ]
        );
        assert_matches!(
            tree.list("/b").unwrap().collect::<Vec<_>>().as_slice(),
            [
                DirEnt {
                    name: "first",
                    kind: DirEntKind::File(_)
                },
                DirEnt {
                    name: "second",
                    kind: DirEntKind::File(_)
                },
                DirEnt {
                    name: "third",
                    kind: DirEntKind::File(_)
                },
            ]
        );
        assert_eq!(tree.get("b/second").unwrap().read().unwrap().as_slice(), b"2");
    }
}
