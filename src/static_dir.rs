use std::ffi::OsStr;
use std::sync::Arc;
use std::collections::HashMap;

use fuser::Errno;
use fuser::FileHandle;
use fuser::INodeNo;
use fuser::FileAttr;
use fuser::ReplyAttr;
use fuser::ReplyEntry;
use fuser::Request;

use crate::fs::TTL;
use crate::file_handler::FileHandler;
use crate::inode_mapping::BackRef;
use crate::inode_mapping::MayHaveBackRef;

pub trait GetAttr: Send + Sync {
    // We insert ino, so the Type does not need to know it's own ino
    fn get_attr(&self, ino: INodeNo) -> Result<FileAttr, Errno>;
}

pub struct DirEntry {
    pub ino: INodeNo,
    pub handler: Box<dyn GetAttr>,
}

pub struct StaticDir {
    attr: FileAttr,
    entries: HashMap<String, DirEntry>
}

impl StaticDir {
    pub fn new(
        parent_ino: INodeNo,
        attr: FileAttr,
        entries: HashMap<String, DirEntry>,
        parent_handler: Box<dyn GetAttr>
    ) -> Arc<Self> {
        let mut s= Self {
            attr,
            entries,
        };

        s.entries.insert(".".to_string(), DirEntry {
            ino: attr.ino, handler: Box::new(attr) });
        s.entries.insert("..".to_string(), DirEntry {
            ino: parent_ino, handler: parent_handler });

        Arc::new(s)
    }
}

impl GetAttr for FileAttr {
    fn get_attr(&self, _ino: INodeNo) -> Result<FileAttr, Errno> {
        Ok(*self)
    }
}

impl FileHandler for StaticDir {
    fn lookup_child(
        &self,
        _req: &Request,
        name: &OsStr,
        reply: ReplyEntry
    ) {
        let name_str = name.to_string_lossy();
        let maybe_entry = self.entries.get(&name_str.to_string());

        let Some(entry) = maybe_entry else {
            reply.error(Errno::ENOENT);
            return;
        };

        let fuser_stat = match entry.handler.get_attr(entry.ino) {
            Ok(attr) => attr,
            Err(e) => {
                reply.error(e);
                return;
            }
        };

        reply.entry(&TTL, &fuser_stat, fuser::Generation(0));
    }

    fn readdir(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        mut reply: fuser::ReplyDirectory,
    ) {
        assert!(ino == self.attr.ino);

        let mut offset_of_next_entry = offset + 1;
        let iter
            = self.entries.iter().skip(offset as usize);

        for (name, entry) in iter {
            let fuser_kind = match entry.handler.get_attr(entry.ino) {
                Ok(attr) => attr.kind,
                Err(_) => {
                    // TODO: pass error code?
                    continue;
                }
            };

            if reply.add(entry.ino, offset_of_next_entry as u64,
                         fuser_kind, name.as_str()) {
                break;
            }
            offset_of_next_entry += 1;
        }

        reply.ok();
    }

    fn getattr(&self, _req: &Request, _ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        reply.attr(&TTL, &self.attr);
    }
}

impl<T: BackRef> MayHaveBackRef<T> for StaticDir {
    fn get_back_ref(&self) -> Option<T> {
        None
    }
}