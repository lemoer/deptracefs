use fuser::{INodeNo, ReplyEntry, Request};
use std::ffi::OsStr;
use fuser::{FileHandle, ReplyDirectory};
use fuser::Errno;

pub trait FileHandler {

    fn lookup_child(
        &self,
        _req: &Request,
        _name: &OsStr,
        reply: ReplyEntry
    ) {
        reply.error(Errno::ENOSYS);
    }

    fn readdir(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _offset: u64,
        reply: ReplyDirectory,
    ) {
        reply.error(Errno::ENOSYS);
    }
}