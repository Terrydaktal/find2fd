//! Bounded physical descent for callers that schedule directories independently.
use super::{descriptor_limit, Buffer, Directory, Failure};
use std::ffi::OsStr;
use std::fs::File;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

/// Budget shared by all workers in a scan, counting parents, not children.
pub struct Handles(Arc<AtomicUsize>);

impl Handles {
    /// Allow a transient pair of directory handles per active worker.
    pub fn for_workers(workers: usize) -> Self {
        let free = descriptor_limit().saturating_sub(16);
        Self::new(free.saturating_sub(workers.saturating_mul(2)).clamp(1, 512))
    }

    pub fn new(limit: usize) -> Self {
        Self(Arc::new(AtomicUsize::new(limit.max(1))))
    }

    fn retain(&self, dir: &mut Directory, prefix: usize) -> Option<Arc<Anchor>> {
        #[allow(deprecated)] // Rust 1.90 predates AtomicUsize::try_update.
        self.0
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1))
            .ok()?;
        Some(Arc::new(Anchor {
            file: dir.anchor(),
            prefix,
            slots: self.0.clone(),
        }))
    }
}

struct Anchor {
    file: Arc<File>,
    prefix: usize,
    slots: Arc<AtomicUsize>,
}

impl Drop for Anchor {
    fn drop(&mut self) {
        self.slots.fetch_add(1, Ordering::Relaxed);
    }
}

pub struct Task {
    path: PathBuf,
    parent: Option<Arc<Anchor>>,
}

pub enum Action {
    Skip,
    Descend,
    Stop,
}

impl Task {
    pub fn root(path: PathBuf) -> Self {
        Self { path, parent: None }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn open(&self) -> Result<Directory, Failure> {
        let bytes = self.path.as_os_str().as_bytes();
        let Some(parent) = &self.parent else {
            return Directory::open(None, bytes);
        };
        // When the handle budget is full, walk from the nearest retained
        // ancestor. Never resolve an unchecked multi-component suffix.
        let mut parts = bytes[parent.prefix..].split(|&b| b == b'/');
        let mut dir = Directory::open(Some(&parent.file), parts.next().unwrap())?;
        for part in parts {
            dir = Directory::open(Some(dir.file()), part)?;
        }
        Ok(dir)
    }

    /// Read one directory and queue only children selected by the visitor.
    /// No allocation per file. The caller owns output ordering and cancellation.
    pub fn visit(
        &self,
        handles: &Handles,
        children: &mut Vec<Self>,
        mut visit: impl FnMut(&OsStr, bool) -> Action,
    ) -> Result<(), Failure> {
        let mut directory = self.open()?;
        let mut raw = Buffer::default();
        let mut anchor = None;
        while let Some(block) = directory.read(&mut raw)? {
            for record in block {
                let record = record?;
                let is_dir = record.kind(&directory)? == b'd';
                let name = OsStr::from_bytes(record.name());
                match visit(name, is_dir) {
                    Action::Stop => return Ok(()),
                    Action::Descend if is_dir => {
                        let path = self.path.join(name);
                        let parent = anchor.get_or_insert_with(|| {
                            let prefix = path.as_os_str().len() - name.len();
                            handles
                                .retain(&mut directory, prefix)
                                .or_else(|| self.parent.clone())
                        });
                        children.push(Self {
                            path,
                            parent: parent.clone(),
                        });
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;

    struct Fixture(PathBuf);

    impl Fixture {
        fn new(name: &str) -> Self {
            let root = std::env::temp_dir().join(format!("fsx-dir-{}-{name}", std::process::id()));
            fs::create_dir(&root).unwrap();
            fs::create_dir_all(root.join("tree/sub/leaf")).unwrap();
            fs::write(root.join("tree/sub/leaf/original"), b"").unwrap();
            Self(root)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn child(task: &Task, handles: &Handles) -> Task {
        let mut children = vec![];
        task.visit(handles, &mut children, |_, _| Action::Descend)
            .unwrap();
        assert_eq!(children.len(), 1);
        children.pop().unwrap()
    }

    #[test]
    fn renamed_parent_keeps_its_identity_under_one_handle_budget() {
        let fixture = Fixture::new("rename");
        let root = fixture.0.join("tree");
        let handles = Handles::new(1);
        let sub = child(&Task::root(root.clone()), &handles);
        fs::rename(&root, fixture.0.join("moved")).unwrap();
        fs::create_dir(&root).unwrap();
        let leaf = child(&sub, &handles);
        drop(sub);
        let mut names = vec![];
        leaf.visit(&handles, &mut vec![], |name, _| {
            names.push(name.to_owned());
            Action::Skip
        })
        .unwrap();
        assert_eq!(names, ["original"]);
        drop(leaf);
        assert_eq!(handles.0.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn replaced_component_is_not_followed_even_with_exhausted_budget() {
        let fixture = Fixture::new("swap");
        let root = fixture.0.join("tree");
        let handles = Handles::new(1);
        let sub = child(&Task::root(root.clone()), &handles);
        let leaf = child(&sub, &handles);
        fs::rename(root.join("sub"), root.join("stash")).unwrap();
        symlink("stash", root.join("sub")).unwrap();
        assert!(sub.open().is_err());
        assert!(leaf.open().is_err());
    }
}
