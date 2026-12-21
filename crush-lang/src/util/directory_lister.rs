use crate::lang::errors::CrushResult;
use std::fs::{ReadDir, read_dir};
/**
A simple wrapper around std::fs::read_dir to allow for unit testing via fakes.

There are two implementations, the real one can be instantiated via the directory_lister() function.
There is also a fake lister for tests, accessible via FakeDirectoryLister::new().

It only allows you to list files and check if they are a directory, so if you need full metadata,
you'll need something cleverer.
*/
use std::path::PathBuf;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Directory {
    pub name: PathBuf,
    pub full_path: PathBuf,
    pub is_directory: bool,
}


pub trait DirectoryLister {
    type DirectoryIter: Iterator<Item = Directory>;

    fn list(&self, path: impl Into<PathBuf>) -> CrushResult<Self::DirectoryIter>;
}

pub struct RealDirectoryLister {}

pub fn directory_lister() -> RealDirectoryLister {
    RealDirectoryLister {}
}

impl DirectoryLister for RealDirectoryLister {
    type DirectoryIter = RealIter;

    fn list(&self, path: impl Into<PathBuf>) -> CrushResult<RealIter> {
        Ok(RealIter {
            read_dir: read_dir(&path.into())?,
        })
    }
}

pub struct RealIter {
    read_dir: ReadDir,
}

impl Iterator for RealIter {
    type Item = Directory;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            /*
               Loop on failure (to skip directories we're not allowed to read) and
               return None when read_dir returns None to terminate iteration
            */
            if let Ok(next) = self.read_dir.next()? {
                let full_path = next.path();
                // `DirEntry::file_type()`/`DirEntry::metadata()` both reflect
                // the entry itself, not what a symlink points at (`lstat`,
                // not `stat`) -- so a symlink to a directory (e.g. macOS's
                // own `/etc` -> `/private/etc`) would otherwise come back
                // `is_directory: false`. Only a symlink needs the extra
                // `fs::metadata` call (which *does* follow it) to find out
                // what it actually points at; every other entry's own
                // `file_type()` already answers this without it.
                let is_directory = next
                    .file_type()
                    .map(|ft| {
                        if ft.is_symlink() {
                            std::fs::metadata(&full_path).map(|m| m.is_dir()).unwrap_or(false)
                        } else {
                            ft.is_dir()
                        }
                    })
                    .unwrap_or(false);
                return Some(Directory {
                    name: PathBuf::from(next.file_name()),
                    full_path,
                    is_directory,
                });
            }
        }
    }
}

// Not `#[cfg(test)]`: `crush`'s own `builtins::fs::rm`/`builtins::fs::walk` unit
// tests use `FakeDirectoryLister` too, and a dependency's `#[cfg(test)]` items are
// never visible to a downstream crate's own code at all (unlike before the
// `lang`/`builtins` crate split, when both lived in one crate and one `cargo test`
// compiled everything, this module included, with `--cfg test`). Compiling this
// small, side-effect-free fake unconditionally costs nothing at runtime -- it's
// simply never constructed outside a test.
pub mod tests {
    use super::*;
    use ordered_map::{Entry, OrderedMap};
    use std::collections::VecDeque;

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct FakeListerEntry {
        pub name: PathBuf,
        pub is_directory: bool,
    }

    pub struct FakeDirectoryLister {
        cwd: PathBuf,
        map: OrderedMap<PathBuf, Vec<FakeListerEntry>>,
    }

    impl FakeDirectoryLister {
        pub fn new(cwd: impl Into<PathBuf>) -> FakeDirectoryLister {
            FakeDirectoryLister {
                map: OrderedMap::new(),
                cwd: cwd.into(),
            }
        }

        pub fn add(
            &mut self,
            path: impl Into<PathBuf>,
            content: &[&str],
        ) -> &mut FakeDirectoryLister {
            let g = path.into();
            let path = if g.is_relative() { self.cwd.join(g) } else { g };

            let mut content = content
                .iter()
                // A reserved character in a name stands for its raw byte, as in a
                // crush string (see the `pua-escape` crate).
                .map(|n| FakeListerEntry {
                    name: pua_escape::to_path_buf(n),
                    is_directory: false,
                })
                .collect::<Vec<_>>();

            match self.map.entry(path.clone()) {
                Entry::Occupied(mut e) => {
                    content.append(&mut e.value().clone());
                    e.insert(content);
                }
                Entry::Vacant(e) => e.insert(content.to_vec()),
            }

            let mut parent = PathBuf::from(path);
            while let Some(p) = parent.parent() {
                let mut v = vec![FakeListerEntry {
                    name: PathBuf::from(parent.components().last().unwrap().as_os_str()),
                    is_directory: true,
                }];

                match self.map.entry(p.to_path_buf()) {
                    Entry::Occupied(mut e) => {
                        if !e.value().contains(&v[0]) {
                            let mut tmp = e.value().clone();
                            tmp.append(&mut v);
                            e.insert(tmp);
                        }
                    }
                    Entry::Vacant(e) => {
                        e.insert(v);
                    }
                }

                parent = p.to_path_buf();
            }
            self
        }
    }

    impl DirectoryLister for FakeDirectoryLister {
        type DirectoryIter = FakeIter;

        fn list(&self, path: impl Into<PathBuf>) -> CrushResult<Self::DirectoryIter> {
            let g = path.into();
            let path = if g.is_relative() {
                self.cwd.join(&g)
            } else {
                g.clone()
            };

            let res = Ok(FakeIter {
                vec: VecDeque::from(
                    self.map
                        .get(&path)
                        .map(|v| {
                            v.iter()
                                .map(|f| Directory {
                                    name: f.name.clone(),
                                    full_path: g.join(&f.name),
                                    is_directory: f.is_directory,
                                })
                                .collect::<Vec<_>>()
                        })
                        .ok_or(format!("Unknown directory {:?}", path))?
                        .clone(),
                ),
            });
            
            res
        }
    }

    pub struct FakeIter {
        vec: VecDeque<Directory>,
    }

    impl Iterator for FakeIter {
        type Item = Directory;

        fn next(&mut self) -> Option<Self::Item> {
            self.vec.pop_front()
        }
    }

    // These two helpers and the `#[test]` functions below them ARE `#[cfg(test)]`,
    // unlike `FakeDirectoryLister` above: `crush`'s own tests construct the fake
    // directly, but have no need to exercise *this* crate's own test functions.
    #[cfg(test)]
    fn as_strs(it: FakeIter) -> Vec<String> {
        let mut res = it
            .map(|d| d.name.to_str().unwrap().to_string())
            .collect::<Vec<_>>();
        res.sort();
        res
    }

    #[cfg(test)]
    fn as_strs_real(it: RealIter) -> Vec<String> {
        let mut res = it
            .map(|d| d.name.to_str().unwrap().to_string())
            .collect::<Vec<_>>();
        res.sort();
        res
    }

    #[cfg(test)]
    #[test]
    fn check_fake() {
        let mut f = FakeDirectoryLister::new("/home/rabbit");
        f.add("a", &vec!["foo", "bar"]);
        f.add("a/baz", &vec!["qux", "pix"]);
        assert_eq!(as_strs(f.list("/home").unwrap()), vec!["rabbit"]);
        assert_eq!(as_strs(f.list("/home/").unwrap()), vec!["rabbit"]);
        assert_eq!(as_strs(f.list("/home/rabbit").unwrap()), vec!["a"]);
        assert_eq!(as_strs(f.list(".").unwrap()), vec!["a"]);
        assert_eq!(
            as_strs(f.list("/home/rabbit/a").unwrap()),
            vec!["bar", "baz", "foo"]
        );
        assert_eq!(as_strs(f.list("a").unwrap()), vec!["bar", "baz", "foo"]);
        assert_eq!(as_strs(f.list("./a").unwrap()), vec!["bar", "baz", "foo"]);
        assert_eq!(as_strs(f.list("a/baz").unwrap()), vec!["pix", "qux"]);
    }

    #[cfg(test)]
    #[test]
    fn check_real() {
        let f = directory_lister();
        // Not a bare relative path: `cargo test`'s per-package working directory is
        // this crate's own root (`crush-lang/`), not the workspace root `example_data/`
        // actually lives under -- unlike before the `lang`/`builtins` crate split,
        // when this test's crate root (then `crush` itself) and the workspace root
        // were one and the same directory.
        let tree = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../example_data/tree");
        assert_eq!(as_strs_real(f.list(tree).unwrap()), vec!["a", "sub"]);
    }
}
