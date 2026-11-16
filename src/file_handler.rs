use fuser::{Request, ReplyEntry};
use std::ffi::OsStr;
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
}