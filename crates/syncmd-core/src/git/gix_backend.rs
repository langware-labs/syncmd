//! `gix`-backed [`GitBackend`]. The only module that imports `gix`; everything else works
//! through the trait so the decision logic stays pure and testable.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use gix::ObjectId;

use crate::error::{Error, Result};
use crate::git::{GitBackend, RepoHandle};
use crate::model::Oid;

/// A [`GitBackend`] implemented with gitoxide.
///
/// It keeps the repository open and remembers what it read (commits, tree entries, the list of
/// ancestors): every group asks about the same history, so a run reads each object once.
#[derive(Default)]
pub struct GixBackend {
    cache: RefCell<Option<Cache>>,
}

impl GixBackend {
    pub fn new() -> Self {
        GixBackend::default()
    }

    /// Run `work` on the cache of `repo`, opening the repository on first use.
    fn with<T>(&self, repo: &RepoHandle, work: impl FnOnce(&mut Cache) -> Result<T>) -> Result<T> {
        let mut slot = self.cache.borrow_mut();
        if slot.as_ref().map_or(true, |c| c.git_dir != repo.git_dir) {
            *slot = Some(Cache {
                git_dir: repo.git_dir.clone(),
                repo: gix::open(&repo.git_dir).map_err(git_err)?,
                ancestors: None,
                commits: HashMap::new(),
                entries: HashMap::new(),
            });
        }
        work(slot.as_mut().expect("cache was just set"))
    }
}

fn git_err(e: impl std::fmt::Display) -> Error {
    Error::Git(e.to_string())
}

fn to_oid(id: ObjectId) -> Oid {
    Oid::new(id.to_hex().to_string())
}

fn parse_oid(oid: &Oid) -> Result<ObjectId> {
    ObjectId::from_hex(oid.as_str().as_bytes()).map_err(git_err)
}

/// What a walk needs from one commit.
struct CommitInfo {
    tree: ObjectId,
    parents: Vec<ObjectId>,
    committed: i64,
}

/// One open repository and everything read from it so far.
struct Cache {
    git_dir: PathBuf,
    repo: gix::Repository,
    ancestors: Option<Rc<Vec<ObjectId>>>,
    commits: HashMap<ObjectId, CommitInfo>,
    /// tree → entry name → the entry's object. Most commits share their sub-trees with their
    /// parent, so a path lookup is a few map hits rather than a few object decodes.
    entries: HashMap<ObjectId, HashMap<Box<[u8]>, ObjectId>>,
}

impl Cache {
    fn commit(&mut self, id: ObjectId) -> Result<&CommitInfo> {
        if !self.commits.contains_key(&id) {
            let commit = self
                .repo
                .find_object(id)
                .map_err(git_err)?
                .try_into_commit()
                .map_err(git_err)?;
            let info = CommitInfo {
                tree: commit.tree_id().map_err(git_err)?.detach(),
                parents: commit.parent_ids().map(|p| p.detach()).collect(),
                committed: commit.committer().map_err(git_err)?.time.seconds,
            };
            self.commits.insert(id, info);
        }
        Ok(&self.commits[&id])
    }

    /// The object `name` points at inside `tree`; `None` if absent or `tree` is not a tree.
    /// A tree is decoded once, whatever is asked of it afterwards.
    fn entry(&mut self, tree: ObjectId, name: &str) -> Result<Option<ObjectId>> {
        if !self.entries.contains_key(&tree) {
            let mut names = HashMap::new();
            if let Ok(tree) = self.repo.find_object(tree).map_err(git_err)?.try_into_tree() {
                for entry in tree.iter() {
                    let entry = entry.map_err(git_err)?;
                    let filename: &[u8] = entry.filename().as_ref();
                    names.insert(filename.into(), entry.oid().to_owned());
                }
            }
            self.entries.insert(tree, names);
        }
        Ok(self.entries[&tree].get(name.as_bytes()).copied())
    }

    /// Blob OID of `path` within `commit`'s tree, or `None` if the path is absent there.
    fn path_oid(&mut self, commit: ObjectId, path: &str) -> Result<Option<ObjectId>> {
        let mut at = self.commit(commit)?.tree;
        for part in path.split('/') {
            match self.entry(at, part)? {
                Some(next) => at = next,
                None => return Ok(None),
            }
        }
        Ok(Some(at))
    }

    fn head(&self) -> Option<ObjectId> {
        self.repo.head_commit().ok().map(|c| c.id)
    }

    /// All commit ids reachable from HEAD, newest-first. Empty if there are no commits.
    fn ancestors(&mut self) -> Result<Rc<Vec<ObjectId>>> {
        if let Some(known) = &self.ancestors {
            return Ok(known.clone());
        }
        let mut out = Vec::new();
        if let Some(head) = self.head() {
            for info in self.repo.rev_walk(Some(head)).all().map_err(git_err)? {
                out.push(info.map_err(git_err)?.id);
            }
        }
        let out = Rc::new(out);
        self.ancestors = Some(out.clone());
        Ok(out)
    }

    /// Did `commit` change `path` relative to its parents? True if the path's blob differs from
    /// every parent (or the commit is a root with the path present).
    fn touched(&mut self, commit: ObjectId, path: &str) -> Result<bool> {
        let here = self.path_oid(commit, path)?;
        let parents = self.commit(commit)?.parents.clone();
        if parents.is_empty() {
            return Ok(here.is_some());
        }
        for parent in parents {
            if self.path_oid(parent, path)? == here {
                return Ok(false); // unchanged vs at least one parent
            }
        }
        // Differs from every parent → this commit added, modified, or deleted the path.
        Ok(true)
    }
}

impl GitBackend for GixBackend {
    fn discover_repo(&self, path: &Path) -> Result<Option<RepoHandle>> {
        // gix::discover wants a directory; if given a file, start from its parent.
        let start = if path.is_file() {
            path.parent().unwrap_or(path)
        } else {
            path
        };
        let repo = match gix::discover(start) {
            Ok(r) => r,
            Err(_) => return Ok(None),
        };
        let workdir = match repo.work_dir() {
            Some(w) => w.to_path_buf(),
            None => return Ok(None), // bare repo — nothing to sync
        };
        let git_dir = repo.git_dir().to_path_buf();
        let shallow = repo.is_shallow();
        Ok(Some(RepoHandle {
            workdir,
            git_dir,
            shallow,
        }))
    }

    fn ls_tree_oids(&self, repo: &RepoHandle, paths: &[&str]) -> Result<Vec<Option<Oid>>> {
        self.with(repo, |c| match c.head() {
            Some(head) => paths.iter().map(|p| Ok(c.path_oid(head, p)?.map(to_oid))).collect(),
            None => Ok(vec![None; paths.len()]),
        })
    }

    fn worktree_oid(&self, repo: &RepoHandle, path: &str) -> Result<Option<Oid>> {
        let abs = repo.workdir.join(path);
        if !abs.is_file() {
            return Ok(None);
        }
        let bytes = std::fs::read(&abs)?;
        // Compute the blob id WITHOUT writing it into the object database.
        self.with(repo, |c| {
            let id = gix::objs::compute_hash(c.repo.object_hash(), gix::objs::Kind::Blob, &bytes);
            Ok(Some(to_oid(id)))
        })
    }

    fn is_dirty(&self, repo: &RepoHandle, path: &str) -> Result<bool> {
        let head = self.ls_tree_oids(repo, &[path])?.into_iter().next().flatten();
        let work = self.worktree_oid(repo, path)?;
        match (head, work) {
            (Some(h), Some(w)) => Ok(h != w),
            (None, Some(_)) => Ok(true), // untracked
            (Some(_), None) => Ok(true), // deleted in worktree
            (None, None) => Ok(false),
        }
    }

    fn log_committer_epoch(&self, repo: &RepoHandle, path: &str) -> Result<Option<i64>> {
        self.with(repo, |c| {
            for &commit in c.ancestors()?.iter() {
                if c.touched(commit, path)? {
                    return Ok(Some(c.commit(commit)?.committed));
                }
            }
            Ok(None)
        })
    }

    fn ls_tree_oids_at(
        &self,
        repo: &RepoHandle,
        commit: &Oid,
        paths: &[&str],
    ) -> Result<Vec<Option<Oid>>> {
        let commit = parse_oid(commit)?;
        self.with(repo, |c| {
            paths.iter().map(|p| Ok(c.path_oid(commit, p)?.map(to_oid))).collect()
        })
    }

    fn rev_list(&self, repo: &RepoHandle, paths: &[&str], max: usize) -> Result<Vec<Oid>> {
        self.with(repo, |c| {
            let mut out = Vec::new();
            for &commit in c.ancestors()?.iter() {
                if out.len() >= max {
                    break;
                }
                for p in paths {
                    if c.touched(commit, p)? {
                        out.push(to_oid(commit));
                        break;
                    }
                }
            }
            Ok(out)
        })
    }

    fn cat_file_blob(&self, repo: &RepoHandle, oid: &Oid) -> Result<Vec<u8>> {
        let id = parse_oid(oid)?;
        self.with(repo, |c| Ok(c.repo.find_object(id).map_err(git_err)?.data.clone()))
    }
}
