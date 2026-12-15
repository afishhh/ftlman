use std::{
    borrow::Cow,
    collections::{BTreeMap, btree_map},
    num::NonZeroU32,
    ops::Deref,
};

pub fn parse_path(path: &str) -> std::io::Result<Vec<&str>> {
    if path.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "vfs path cannot be empty",
        ));
    }

    let mut result = Vec::new();

    for part in path.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }

        if part == ".." {
            _ = result.pop();
            continue;
        }

        result.push(part)
    }

    Ok(result)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct DirId(NonZeroU32);

impl DirId {
    const ROOT: Self = Self(NonZeroU32::MIN);
    const FIRST_UNUSED: Self = Self(NonZeroU32::new(2).unwrap());
}

pub type NodeKey = (DirId, Cow<'static, str>);

pub enum NodeKind<L> {
    File(L),
    Directory(DirId),
}

struct DirIdAllocator(DirId);

impl DirIdAllocator {
    fn next(&mut self) -> DirId {
        let next = self.0;
        self.0 = DirId(self.0.0.checked_add(1).unwrap());
        next
    }
}

pub struct PathBTree<L> {
    dirid_alloc: DirIdAllocator,
    tree: BTreeMap<NodeKey, NodeKind<L>>,
}

enum TraversalMode<'a, L> {
    CreateMissing(&'a mut PathBTree<L>),
    Normal(&'a PathBTree<L>),
}

impl<'a, L> Deref for TraversalMode<'a, L> {
    type Target = PathBTree<L>;

    fn deref(&self) -> &Self::Target {
        match self {
            TraversalMode::CreateMissing(this) => this,
            TraversalMode::Normal(this) => this,
        }
    }
}

impl<L> PathBTree<L> {
    pub fn new() -> Self {
        Self {
            dirid_alloc: DirIdAllocator(DirId::FIRST_UNUSED),
            tree: BTreeMap::new(),
        }
    }

    fn mkdir_at_unchecked(&mut self, dir: DirId, name: Cow<'static, str>) -> DirId {
        let index = self.dirid_alloc.next();
        _ = self.tree.insert((dir, name), NodeKind::Directory(index));
        index
    }

    fn traverse_directories(mut this: TraversalMode<'_, L>, root: DirId, dirs: &[&str]) -> std::io::Result<DirId> {
        let mut current = root;

        for &component in dirs {
            current = match this.tree.get(&(current, Cow::Borrowed(component))) {
                Some(&NodeKind::Directory(child)) => child,
                Some(NodeKind::File(_)) => return Err(std::io::ErrorKind::NotADirectory.into()),
                None => match &mut this {
                    TraversalMode::CreateMissing(this) => {
                        this.mkdir_at_unchecked(current, Cow::Owned(component.into()))
                    }
                    TraversalMode::Normal(_) => {
                        return Err(std::io::ErrorKind::NotFound.into());
                    }
                },
            };
        }

        Ok(current)
    }

    pub fn get<'a>(&'a self, path: &[&'a str]) -> std::io::Result<NodeKind<&'a L>> {
        let Some((last, path)) = path.split_last() else {
            return Ok(NodeKind::Directory(DirId::ROOT));
        };
        let dir = Self::traverse_directories(TraversalMode::Normal(self), DirId::ROOT, path)?;

        match self.tree.get(&(dir, Cow::Borrowed(last))) {
            Some(NodeKind::File(file)) => Ok(NodeKind::File(file)),
            Some(&NodeKind::Directory(dir)) => Ok(NodeKind::Directory(dir)),
            None => Err(std::io::ErrorKind::NotFound.into()),
        }
    }

    pub fn list(&self, dir: DirId) -> btree_map::Range<'_, NodeKey, NodeKind<L>> {
        self.tree
            .range((dir, Cow::Borrowed(""))..(DirId(dir.0.checked_add(1).unwrap()), Cow::Borrowed("")))
    }

    pub fn traverse_to_dir(&self, path: &[&str]) -> std::io::Result<DirId> {
        Self::traverse_directories(TraversalMode::Normal(self), DirId::ROOT, path)
    }

    pub fn traverse_to_file(
        &mut self,
        path: &str,
        create_dirs: bool,
    ) -> std::io::Result<btree_map::Entry<'_, NodeKey, NodeKind<L>>> {
        let mut components = parse_path(path)?;
        let last = match components.pop() {
            Some(component) => component,
            None => return Err(std::io::ErrorKind::IsADirectory.into()),
        };

        let dir = Self::traverse_directories(
            if create_dirs {
                TraversalMode::CreateMissing(self)
            } else {
                TraversalMode::Normal(self)
            },
            DirId::ROOT,
            &components[..],
        )?;
        Ok(self.tree.entry((dir, Cow::Owned(last.into()))))
    }
}
