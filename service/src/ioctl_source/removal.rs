//! Handles for one connection to the sound device. Old notifications and old
//! readers refer to this connection even after the next one has opened.

use std::collections::HashMap;
use std::io;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Phase {
    Open,
    QueryRemove,
    Reopen,
}

#[derive(Clone, Copy)]
pub(crate) enum Notice {
    QueryRemove,
    QueryFailed,
    Removed,
    Arrived,
}

pub(crate) struct DeviceFiles<H> {
    pub(crate) phase: Phase,
    next: usize,
    files: HashMap<usize, H>,
}

impl<H> DeviceFiles<H> {
    pub(crate) fn new() -> Self {
        Self {
            phase: Phase::Open,
            next: 0,
            files: HashMap::new(),
        }
    }

    pub(crate) fn insert(&mut self, file: H) -> io::Result<usize> {
        if self.phase != Phase::Open {
            return Err(io::Error::other("The sound device is restarting"));
        }
        let id = self.next;
        self.next += 1;
        self.files.insert(id, file);
        Ok(id)
    }

    pub(crate) fn get(&self, id: usize) -> io::Result<&H> {
        self.files
            .get(&id)
            .ok_or_else(|| io::Error::other("The sound device was closed"))
    }

    pub(crate) fn close(&mut self, id: usize) {
        self.files.remove(&id);
    }

    /// How many files of this connection are open.
    pub(crate) fn open_files(&self) -> usize {
        self.files.len()
    }

    pub(crate) fn notice(&mut self, notice: Notice) {
        match (notice, self.phase) {
            (Notice::QueryRemove, Phase::Open) => {
                self.phase = Phase::QueryRemove;
                self.files.clear();
            }
            (Notice::Removed, _) => {
                self.phase = Phase::Reopen;
                self.files.clear();
            }
            (Notice::QueryFailed | Notice::Arrived, Phase::QueryRemove) => {
                self.phase = Phase::Reopen
            }
            _ => {}
        }
    }
}
