//! The simulated disk.
//!
//! Every change is pending until a flush. A power cut keeps any mix of the
//! pending changes, and possibly only the first part of one. Growing a file
//! and filling it are separate changes, so space can exist without its data;
//! it then reads as noise, as on a real disk.
#![forbid(unsafe_code)]

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use crate::storage::{ClaimError, FlushKind, Flushed, Storage, StorageFile};

#[derive(Clone)]
enum Change {
    Grow(usize),
    SetLen(usize),
    Data(usize, Vec<u8>),
}

#[derive(Clone)]
enum DirChange {
    Add(PathBuf, usize),
    Remove(PathBuf),
    Rename(PathBuf, PathBuf, usize),
}

#[derive(Clone, Default)]
struct Inode {
    /// What programs see.
    cache: Vec<u8>,
    /// What a power cut cannot take away.
    durable: Vec<u8>,
    pending: Vec<Change>,
    reserved: usize,
    locked: bool,
}

#[derive(Clone, Default)]
struct World {
    files: Vec<Inode>,
    names: BTreeMap<PathBuf, usize>,
    durable_names: BTreeMap<PathBuf, usize>,
    dir_pending: Vec<DirChange>,
    ops: u64,
    stop_at: Option<u64>,
    dead: bool,
    capacity: Option<usize>,
    flushes: u64,
    fail_flush: Option<u64>,
    block_log: bool,
    replacing: bool,
    hidden: Option<OsString>,
}

/// A simulated disk. Clones share the same disk.
#[derive(Clone, Default)]
pub(crate) struct Sim(Rc<RefCell<World>>);

pub(crate) struct SimFile {
    sim: Sim,
    ino: usize,
    locked: bool,
}

impl Drop for SimFile {
    fn drop(&mut self) {
        if self.locked
            && let Ok(mut world) = self.sim.0.try_borrow_mut()
        {
            world.files[self.ino].locked = false;
        }
    }
}

fn gone() -> io::Error {
    io::Error::other("the simulated machine has stopped")
}

fn full() -> io::Error {
    io::Error::from(ErrorKind::StorageFull)
}

fn noise(at: usize) -> u8 {
    (at.wrapping_mul(131).wrapping_add(89) % 251) as u8 | 1
}

fn resize(bytes: &mut Vec<u8>, len: usize) {
    bytes.truncate(len);
    while bytes.len() < len {
        bytes.push(noise(bytes.len()));
    }
}

fn apply(bytes: &mut Vec<u8>, change: &Change, part: usize) {
    match change {
        Change::Grow(len) => {
            if *len > bytes.len() {
                resize(bytes, *len);
            }
        }
        Change::SetLen(len) => resize(bytes, *len),
        Change::Data(at, data) => {
            let keep = data.len().min(part);
            let room = bytes.len().saturating_sub(*at).min(keep);
            if room > 0 {
                bytes[*at..*at + room].copy_from_slice(&data[..room]);
            }
        }
    }
}

fn apply_dir(names: &mut BTreeMap<PathBuf, usize>, change: &DirChange) {
    match change {
        DirChange::Add(path, ino) => {
            names.insert(path.clone(), *ino);
        }
        DirChange::Remove(path) => {
            names.remove(path);
        }
        DirChange::Rename(from, to, ino) => {
            names.remove(from);
            names.insert(to.clone(), *ino);
        }
    }
}

impl World {
    /// Counts an operation. The one that reaches `stop_at` still happens, but
    /// its caller never hears about it.
    fn op(&mut self) -> io::Result<()> {
        if self.dead {
            return Err(gone());
        }
        self.ops += 1;
        self.dead = self.stop_at == Some(self.ops);
        Ok(())
    }

    fn answer<T>(&self, value: T) -> io::Result<T> {
        if self.dead { Err(gone()) } else { Ok(value) }
    }

    fn used(&self) -> usize {
        self.files
            .iter()
            .map(|f| f.cache.len().max(f.reserved))
            .sum()
    }

    fn free(&self) -> usize {
        self.capacity
            .map_or(usize::MAX, |c| c.saturating_sub(self.used()))
    }

    fn is_log(&self, ino: usize) -> bool {
        self.names
            .iter()
            .any(|(p, i)| *i == ino && p.extension().is_some_and(|e| e == "wavlog"))
    }

    /// The world after a restart: what is durable is all there is.
    fn restarted(files: Vec<Vec<u8>>, names: BTreeMap<PathBuf, usize>, old: &World) -> Sim {
        let files = files
            .into_iter()
            .map(|bytes| Inode {
                cache: bytes.clone(),
                durable: bytes,
                ..Inode::default()
            })
            .collect();
        Sim(Rc::new(RefCell::new(World {
            files,
            names: names.clone(),
            durable_names: names,
            replacing: old.replacing,
            hidden: old.hidden.clone(),
            ..World::default()
        })))
    }
}

impl Sim {
    /// Puts a finished file on the disk. `list` does not show it, as if it had
    /// appeared between listing and renaming.
    pub(crate) fn put_hidden(&self, path: &Path, bytes: &[u8]) {
        let mut world = self.0.borrow_mut();
        let ino = world.files.len();
        world.files.push(Inode {
            cache: bytes.to_vec(),
            durable: bytes.to_vec(),
            ..Inode::default()
        });
        world.names.insert(path.to_path_buf(), ino);
        world.durable_names.insert(path.to_path_buf(), ino);
        world.hidden = path.file_name().map(OsString::from);
    }

    pub(crate) fn stop_at(&self, op: u64) {
        let mut world = self.0.borrow_mut();
        world.ops = 0;
        world.stop_at = Some(op);
    }

    pub(crate) fn set_capacity(&self, bytes: usize) {
        self.0.borrow_mut().capacity = Some(bytes);
    }

    /// The flush with this number fails, loses its data, and later flushes
    /// report success.
    pub(crate) fn fail_flush(&self, number: u64) {
        self.0.borrow_mut().fail_flush = Some(number);
    }

    pub(crate) fn block_log(&self) {
        self.0.borrow_mut().block_log = true;
    }

    /// A broken disk whose rename replaces files.
    pub(crate) fn replacing(&self) {
        self.0.borrow_mut().replacing = true;
    }

    pub(crate) fn ops(&self) -> u64 {
        self.0.borrow().ops
    }

    pub(crate) fn flushes(&self) -> u64 {
        self.0.borrow().flushes
    }

    pub(crate) fn dead(&self) -> bool {
        self.0.borrow().dead
    }

    pub(crate) fn used(&self) -> usize {
        self.0.borrow().used()
    }

    pub(crate) fn paths(&self) -> Vec<PathBuf> {
        self.0.borrow().names.keys().cloned().collect()
    }

    pub(crate) fn bytes(&self, path: &Path) -> Option<Vec<u8>> {
        let world = self.0.borrow();
        world
            .names
            .get(path)
            .map(|ino| world.files[*ino].cache.clone())
    }

    pub(crate) fn edit(&self, path: &Path, edit: impl FnOnce(&mut Vec<u8>)) {
        let mut world = self.0.borrow_mut();
        if let Some(ino) = world.names.get(path).copied() {
            let file = &mut world.files[ino];
            edit(&mut file.cache);
            file.durable = file.cache.clone();
        }
    }

    pub(crate) fn delete(&self, path: &Path) {
        let mut world = self.0.borrow_mut();
        world.names.remove(path);
        world.durable_names.remove(path);
    }

    /// An independent copy, with nothing locked.
    pub(crate) fn copy(&self) -> Sim {
        let mut world = self.0.borrow().clone();
        for file in &mut world.files {
            file.locked = false;
        }
        Sim(Rc::new(RefCell::new(world)))
    }

    /// The program was killed; the system lives on and keeps every write.
    pub(crate) fn killed(&self) -> Sim {
        let world = self.0.borrow();
        let files = world.files.iter().map(|f| f.cache.clone()).collect();
        World::restarted(files, world.names.clone(), &world)
    }

    /// The size of each pending change. Zero means it cannot be cut.
    pub(crate) fn pending(&self) -> Vec<usize> {
        let world = self.0.borrow();
        let files = world
            .files
            .iter()
            .flat_map(|f| &f.pending)
            .map(|c| match c {
                Change::Data(_, data) => data.len(),
                _ => 0,
            });
        files.chain(world.dir_pending.iter().map(|_| 0)).collect()
    }

    /// A power cut. `keep` gets the number of each pending change, and says
    /// how many of its bytes survive, or `None`.
    pub(crate) fn cut(&self, mut keep: impl FnMut(usize) -> Option<usize>) -> Sim {
        let world = self.0.borrow();
        let mut number = 0;
        let mut files = Vec::new();
        for file in &world.files {
            let mut bytes = file.durable.clone();
            for change in &file.pending {
                if let Some(part) = keep(number) {
                    apply(&mut bytes, change, part);
                }
                number += 1;
            }
            files.push(bytes);
        }
        let mut names = world.durable_names.clone();
        for change in &world.dir_pending {
            if keep(number).is_some() {
                apply_dir(&mut names, change);
            }
            number += 1;
        }
        World::restarted(files, names, &world)
    }
}

impl Storage for Sim {
    type File = SimFile;

    fn create(&self, path: &Path) -> io::Result<SimFile> {
        let mut world = self.0.borrow_mut();
        world.op()?;
        if world.names.contains_key(path) {
            return Err(ErrorKind::AlreadyExists.into());
        }
        let ino = world.files.len();
        world.files.push(Inode {
            locked: true,
            ..Inode::default()
        });
        world.names.insert(path.to_path_buf(), ino);
        world
            .dir_pending
            .push(DirChange::Add(path.to_path_buf(), ino));
        world.answer(())?;
        Ok(SimFile {
            sim: self.clone(),
            ino,
            locked: true,
        })
    }

    fn claim(&self, path: &Path, _without_lock: bool) -> Result<SimFile, ClaimError> {
        let mut world = self.0.borrow_mut();
        if world.dead {
            return Err(ClaimError::Io(gone()));
        }
        let Some(ino) = world.names.get(path).copied() else {
            return Err(ClaimError::Gone);
        };
        if world.files[ino].locked {
            return Err(ClaimError::InUse);
        }
        world.files[ino].locked = true;
        Ok(SimFile {
            sim: self.clone(),
            ino,
            locked: true,
        })
    }

    fn list(&self, folder: &Path) -> io::Result<Vec<OsString>> {
        let world = self.0.borrow();
        let names = world
            .names
            .keys()
            .filter(|p| p.parent() == Some(folder))
            .filter_map(|p| p.file_name())
            .filter(|n| world.hidden.as_deref() != Some(*n))
            .map(OsString::from)
            .collect();
        world.answer(names)
    }

    fn open_read(&self, path: &Path) -> io::Result<SimFile> {
        let world = self.0.borrow();
        world.answer(())?;
        let ino = world.names.get(path).copied();
        ino.map(|ino| SimFile {
            sim: self.clone(),
            ino,
            locked: false,
        })
        .ok_or_else(|| ErrorKind::NotFound.into())
    }

    fn publish(&self, file: &mut SimFile, from: &Path, to: &Path) -> io::Result<()> {
        let mut world = self.0.borrow_mut();
        world.op()?;
        if world.names.contains_key(to) && !world.replacing {
            return Err(ErrorKind::AlreadyExists.into());
        }
        let change = DirChange::Rename(from.to_path_buf(), to.to_path_buf(), file.ino);
        apply_dir(&mut world.names, &change);
        world.dir_pending.push(change);
        world.answer(())
    }

    fn flush_folder(&self, _folder: &Path) -> io::Result<()> {
        let mut world = self.0.borrow_mut();
        world.op()?;
        world.answer(())?;
        for change in std::mem::take(&mut world.dir_pending) {
            apply_dir(&mut world.durable_names, &change);
        }
        Ok(())
    }

    fn remove(&self, file: SimFile, path: &Path) -> io::Result<()> {
        let result = {
            let mut world = self.0.borrow_mut();
            world.op().and_then(|()| {
                world.names.remove(path);
                world
                    .dir_pending
                    .push(DirChange::Remove(path.to_path_buf()));
                world.answer(())
            })
        };
        drop(file);
        result
    }

    fn free_space(&self, _folder: &Path) -> io::Result<Option<u64>> {
        let world = self.0.borrow();
        Ok(world.capacity.map(|_| world.free() as u64))
    }

    fn is_local(&self, _folder: &Path) -> io::Result<bool> {
        Ok(true)
    }
}

impl StorageFile for SimFile {
    fn write_at(&mut self, offset: u64, bytes: &[u8]) -> io::Result<usize> {
        let mut world = self.sim.0.borrow_mut();
        world.op()?;
        if world.block_log && world.is_log(self.ino) {
            return Err(full());
        }
        let at = offset as usize;
        let free = world.free();
        let file = &mut world.files[self.ino];
        let held = file.cache.len().max(file.reserved);
        let over = (at + bytes.len()).saturating_sub(held).saturating_sub(free);
        let fit = bytes.len().saturating_sub(over);
        if fit == 0 {
            return Err(full());
        }
        let end = at + fit;
        if end > file.durable.len() {
            file.pending.push(Change::Grow(end));
        }
        file.pending.push(Change::Data(at, bytes[..fit].to_vec()));
        if end > file.cache.len() {
            resize(&mut file.cache, end);
        }
        file.cache[at..end].copy_from_slice(&bytes[..fit]);
        world.answer(fit)
    }

    fn read_at(&mut self, offset: u64, out: &mut [u8]) -> io::Result<usize> {
        let world = self.sim.0.borrow();
        world.answer(())?;
        let bytes = &world.files[self.ino].cache;
        let from = (offset as usize).min(bytes.len());
        let n = out.len().min(bytes.len() - from);
        out[..n].copy_from_slice(&bytes[from..from + n]);
        Ok(n)
    }

    fn len(&mut self) -> io::Result<u64> {
        let world = self.sim.0.borrow();
        world.answer(world.files[self.ino].cache.len() as u64)
    }

    fn flush(&mut self, _kind: FlushKind) -> io::Result<Flushed> {
        let mut world = self.sim.0.borrow_mut();
        world.op()?;
        world.answer(())?;
        world.flushes += 1;
        let fails = world.fail_flush == Some(world.flushes);
        let file = &mut world.files[self.ino];
        let pending = std::mem::take(&mut file.pending);
        if fails {
            return Err(io::Error::other("simulated flush failure"));
        }
        for change in &pending {
            apply(&mut file.durable, change, usize::MAX);
        }
        Ok(Flushed::AsAsked)
    }

    fn reserve(&mut self, end: u64) -> io::Result<bool> {
        let mut world = self.sim.0.borrow_mut();
        world.op()?;
        let free = world.free();
        let file = &mut world.files[self.ino];
        let held = file.cache.len().max(file.reserved);
        if (end as usize).saturating_sub(held) > free {
            return Err(full());
        }
        file.reserved = file.reserved.max(end as usize);
        world.answer(true)
    }

    fn set_len(&mut self, len: u64) -> io::Result<()> {
        let mut world = self.sim.0.borrow_mut();
        world.op()?;
        let file = &mut world.files[self.ino];
        file.reserved = 0;
        resize(&mut file.cache, len as usize);
        file.pending.push(Change::SetLen(len as usize));
        world.answer(())
    }
}
