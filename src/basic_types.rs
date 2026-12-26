use std::fmt::Debug;
use nix::sys::stat;

#[derive(Clone,Hash,Eq,PartialEq)]
pub struct Location<P> {
    pub parent: P,
    pub name: String,
}

impl<P: std::fmt::Display> std::fmt::Display for Location<P> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.parent, self.name)
    }
}

#[derive(Eq, Hash, PartialEq, Clone)]
pub struct Path {
    pub parts: Vec<String>
}

impl std::fmt::Display for Path {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "@/{}", self.parts.join("/"))
    }
}

impl Debug for Path {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "@/{}", self.parts.join("/"))
    }
}

#[derive(Eq, Hash, PartialEq, Clone, Debug)]
pub struct LowerInodeId {
    dev: u64,
    ino: u64
}

impl std::fmt::Display for LowerInodeId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "LID({},{})", self.dev, self.ino)
    }
}

impl LowerInodeId {
    pub fn from_stat_result(stat: &stat::FileStat) -> Self {
        LowerInodeId {
            dev: stat.st_dev,
            ino: stat.st_ino,
        }
    }
}