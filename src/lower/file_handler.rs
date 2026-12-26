use fuser::{INodeNo, LockOwner, OpenFlags, ReplyAttr, ReplyData, ReplyEmpty, ReplyEntry, Request, WriteFlags};
use std::ffi::OsStr;
use fuser::{FileHandle, ReplyDirectory};
use fuser::Errno;

use crate::lower::file_types::passthrough_file::PassthroughFile;

pub trait FileHandler: Send + Sync {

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

    fn create_child(
        &self,
        _req: &Request,
        _name: &OsStr,
        _mode: u32,
        _umask: u32,
        _flags: i32,
        reply: fuser::ReplyCreate,
    ) {
        reply.error(Errno::ENOSYS);
    }

    fn unlink_child(
        &self,
        _req: &Request,
        _name: &OsStr,
        reply: ReplyEmpty,
    ) {
        reply.error(Errno::ENOSYS);
    }

    fn open(
        &self,
        _req: &Request,
        _flags: OpenFlags,
        reply: fuser::ReplyOpen,
    ) {
        reply.error(Errno::ENOSYS);
    }

    fn read(
        &self,
        _req: &Request,
        _fh: FileHandle,
        _offset: u64,
        _size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyData,
    ) {
        reply.error(Errno::ENOSYS);
    }

    fn write(
        &self,
        _req: &Request,
        _fh: FileHandle,
        _offset: u64,
        _data: &[u8],
        _write_flags: WriteFlags,
        _open_flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: fuser::ReplyWrite,
    ) {
        reply.error(Errno::ENOSYS);
    }

    fn getattr(&self, _req: &Request, _ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        reply.error(Errno::ENOSYS);
    }

    fn setattr(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _mode: Option<u32>,
        _uid: Option<u32>,
        _gid: Option<u32>,
        _size: Option<u64>,
        _atime: Option<fuser::TimeOrNow>,
        _mtime: Option<fuser::TimeOrNow>,
        _ctime: Option<std::time::SystemTime>,
        _fh: Option<FileHandle>,
        _crtime: Option<std::time::SystemTime>, // only used in macos
        _chgtime: Option<std::time::SystemTime>, // only used in macos
        _bkuptime: Option<std::time::SystemTime>, // only used in macos
        _flags: Option<fuser::BsdFileFlags>, // only used in macos
        reply: ReplyAttr,
    ) {
        reply.error(Errno::ENOSYS);
    }

    fn mkdir(
        &self,
        _req: &Request,
        _name: &OsStr,
        _mode: u32,
        _umask: u32,
        reply: ReplyEntry,
    ) {
        reply.error(Errno::ENOSYS);
    }

    fn as_passthrough(&self) -> Option<&PassthroughFile> {
        None
    }
}
