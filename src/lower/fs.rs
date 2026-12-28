
use std::ops::Deref;
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::ptr;
use std::sync::Arc;
use std::sync::Mutex;

use std::cell::Cell;
use std::ffi::OsStr;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::UNIX_EPOCH;

use fuser::Errno;
use fuser::FileAttr;
use fuser::FileHandle;
use fuser::FileType;
use fuser::Filesystem;
use fuser::FopenFlags;
use fuser::INodeNo;
use fuser::LockOwner;
use fuser::OpenFlags;
use fuser::RenameFlags;
use fuser::ReplyAttr;
use fuser::ReplyData;
use fuser::ReplyDirectory;
use fuser::ReplyEmpty;
use fuser::ReplyEntry;
use fuser::Request;

use fuser::WriteFlags;
use nix::fcntl::OFlag;
use nix::sys::stat;
use nix::sys::stat::Mode;
use nix::sys::stat::SFlag;

use crate::action::Action;
use crate::basic_types::LowerInodeId;
use crate::lower::file_handler::FileHandler;
use crate::lower::file_types::passthrough_file::NixResult;
use crate::lower::file_types::passthrough_file::PassthroughFile;
use crate::lower::file_types::passthrough_file::OpResultWithAdditionalStat;
use crate::lower::file_types::passthrough_file::name_to_string;
use crate::lower::file_types::passthrough_file::passthrough_fsync;
use crate::lower::file_types::passthrough_file::passthrough_link;
use crate::lower::file_types::passthrough_file::passthrough_mknod;
use crate::lower::file_types::passthrough_file::passthrough_readlink;
use crate::lower::file_types::passthrough_file::passthrough_rename;
use crate::lower::file_types::passthrough_file::passthrough_rmdir;
use crate::lower::file_types::passthrough_file::passthrough_symlink;
use crate::lower::open_files::OpenFiles;

thread_local! {
    static THREAD_INDEX: Cell<Option<usize>> = const { Cell::new(None) };
}

pub const TTL: Duration = Duration::ZERO; // 1 second

const HELLO_TXT_CONTENT: &str = "Hello World!\n";

const HELLO_TXT_ATTR: FileAttr = FileAttr {
    ino: INodeNo(2),
    size: 13,
    blocks: 1,
    atime: UNIX_EPOCH, // 1970-01-01 00:00:00
    mtime: UNIX_EPOCH,
    ctime: UNIX_EPOCH,
    crtime: UNIX_EPOCH,
    kind: FileType::RegularFile,
    perm: 0o644,
    nlink: 1,
    uid: 501,
    gid: 20,
    rdev: 0,
    flags: 0,
    blksize: 512,
};

const STATS_PER_THREAD_ATTR: FileAttr = FileAttr {
    ino: INodeNo(3),
    size: 0, // Dynamic content, size will be determined at read time
    blocks: 0,
    atime: UNIX_EPOCH,
    mtime: UNIX_EPOCH,
    ctime: UNIX_EPOCH,
    crtime: UNIX_EPOCH,
    kind: FileType::RegularFile,
    perm: 0o444,
    nlink: 1,
    uid: 501,
    gid: 20,
    rdev: 0,
    flags: 0,
    blksize: 512,
};

pub fn mode_to_fuser_kind(mode: u32) -> FileType {
    let kind = stat::SFlag::from_bits_truncate(mode) & stat::SFlag::S_IFMT;

    match kind {
        stat::SFlag::S_IFIFO => FileType::NamedPipe,
        stat::SFlag::S_IFCHR => FileType::CharDevice,
        stat::SFlag::S_IFDIR => FileType::Directory,
        stat::SFlag::S_IFBLK => FileType::BlockDevice,
        stat::SFlag::S_IFREG => FileType::RegularFile,
        stat::SFlag::S_IFLNK => FileType::Symlink,
        stat::SFlag::S_IFSOCK => FileType::Socket,
        _ => panic!("Unknown file type: {:o}", kind.bits()),
    }
}

pub fn stat_to_fuser_stat(fuse_ino: &INodeNo, stat: &stat::FileStat) -> FileAttr {
    FileAttr {
        ino: fuse_ino.clone(),
        size: stat.st_size as u64,
        blocks: stat.st_blocks as u64,
        atime: UNIX_EPOCH + Duration::from_secs(stat.st_atime as u64),
        mtime: UNIX_EPOCH + Duration::from_secs(stat.st_mtime as u64),
        ctime: UNIX_EPOCH + Duration::from_secs(stat.st_ctime as u64),
        crtime: UNIX_EPOCH, // Not available in nix::sys::stat::FileStat
        kind: mode_to_fuser_kind(stat.st_mode),
        perm: (stat.st_mode & 0o7777) as u16,
        nlink: stat.st_nlink as u32,
        uid: stat.st_uid,
        gid: stat.st_gid,
        rdev: stat.st_rdev as u32,
        flags: 0, // Not available in nix::sys::stat::FileStat
        blksize: stat.st_blksize as u32,
    }
}

fn nix_res_to_i32_result<T>(res: Result<T, nix::Error>) -> Result<T, i32> {
    match res {
        Ok(v) => Ok(v),
        Err(e) => Err(e as i32),
    }
}

pub trait FileHandlerResolver {
    type Handler: FileHandler + ?Sized;
    type DerefHandler: Deref<Target = Self::Handler>;

    fn get_file_handler(&self, inode: &INodeNo) -> Option<Self::DerefHandler>;
}

pub struct DepTraceFS<T>
where
    T: Deref + Send + Sync + 'static,
    <T as Deref>::Target: FileHandlerResolver,
{
    reads_per_thread: Vec<AtomicU64>,
    next_thread_index: AtomicUsize,

    inode_mapping: T,

    open_files: Arc<Mutex<OpenFiles>>,

    allow_foreign_access: bool,
    fuse_uid: nix::unistd::Uid,
    fuse_gid: nix::unistd::Gid,
}

impl<T> DepTraceFS<T>
where
    T: Deref + Send + Sync + 'static,
    <T as Deref>::Target: FileHandlerResolver,
{
    pub fn new(n_threads: usize, inode_mapping: T, allow_foreign_access: bool, open_files: Arc<Mutex<OpenFiles>>) -> Self {
        DepTraceFS {
            reads_per_thread: (0..n_threads)
                .map(|_| AtomicU64::new(0))
                .collect(),
            next_thread_index: AtomicUsize::new(0),

            inode_mapping: inode_mapping,

            open_files: open_files,

            allow_foreign_access: allow_foreign_access,
            fuse_gid: nix::unistd::Gid::current(),
            fuse_uid: nix::unistd::Uid::current(),
        }
    }

    fn stats_content(&self) -> String {
        let mut content = String::new();
        for count in &self.reads_per_thread {
            // Fixed-width so the file size never changes as the counters grow: readers
            // that observe a size change mid-read can see torn content stitched together
            // from two different snapshots
            content.push_str(&format!("{:020}\n", count.load(Ordering::Relaxed)));
        }
        content
    }

    fn assert_same_rights(&self, req: &Request, ino: INodeNo) {
        if self.allow_foreign_access {
            return;
        }

        let uid = req.uid();
        let gid = req.gid();

        assert!(self.fuse_uid == nix::unistd::Uid::from_raw(uid),
            "process with user {} tried to access inode {}, but we run with user {}", uid, ino.0, self.fuse_uid);
        assert!(self.fuse_gid == nix::unistd::Gid::from_raw(gid),
            "process with gid {} tried to access inode {}, but we run with group {}", gid, ino.0, self.fuse_gid);
    }

    fn assert_same_rights_no_ino(&self, req: &Request) {
        if self.allow_foreign_access {
            return;
        }

        let uid = req.uid();
        let gid = req.gid();

        assert!(self.fuse_uid == nix::unistd::Uid::from_raw(uid),
            "process with user {} tried to access, but we run with user {}", uid, self.fuse_uid);
        assert!(self.fuse_gid == nix::unistd::Gid::from_raw(gid),
            "process with gid {} tried to access, but we run with group {}", gid, self.fuse_gid);
    }

    fn get_passthrough_fh(&self, ino: INodeNo) -> Option<Arc<PassthroughFile>> {
        let Some(access_handle) = self.inode_mapping.get_file_handler(&ino)
        else {
            panic!("No access handle found for inode {}", ino.0);
        };

        access_handle.as_passthrough().map(|f| Arc::new(f.clone()))
    }

    fn expect_success<T2>(&self, res: NixResult<T2>, op_name: &str) -> T2 {
        match res {
            Ok(val) => val,
            Err(errno) => panic!("Expected success for meta op {} but got error: {}", op_name, errno),
        }
    }

    fn get_fh_in_same_view(
        &self,
        ino1: INodeNo,
        ino2: INodeNo,
    ) -> Result<(Arc<PassthroughFile>, Arc<PassthroughFile>), Errno> {
        let Some(fh1)
            = self.get_passthrough_fh(ino1)
        else {
            return Err(Errno::ENOTSUP);
        };
        let Some(fh2)
            = self.get_passthrough_fh(ino2)
        else {
            return Err(Errno::ENOTSUP);
        };
        if !ptr::eq(fh1.view.as_ref(), fh2.view.as_ref()) {
            return Err(Errno::EXDEV);
        }
        Ok((fh1, fh2))
    }

    fn op_stat_res_to_res_with_lower_id(
        &self,
        res: &OpResultWithAdditionalStat,
    ) -> Result<LowerInodeId, i32> {
        match res {
            OpResultWithAdditionalStat::OpSucceeded(stat_res) => {
                let stat = self.expect_success(stat_res.clone(), "stat()");
                Ok(LowerInodeId::from_stat_result(&stat))
            }
            OpResultWithAdditionalStat::OpError(errno) => Err(errno.clone() as i32),
        }
    }

    fn expect_passthrough_fh(&self, ino: INodeNo) -> Arc<PassthroughFile> {
        let Some(fh) = self.get_passthrough_fh(ino) else {
            panic!("No access handle found for inode {}", ino.0);
        };
        fh
    }
}

impl<T> Filesystem for DepTraceFS<T>
where
    T: Deref + Send + Sync + 'static,
    <T as Deref>::Target: FileHandlerResolver,
{
    fn lookup(&self, req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        self.assert_same_rights(req, parent);

        match self.inode_mapping.get_file_handler(&parent) {
            None => {
                if u64::from(parent) == 1 && name.to_str() == Some("hello.txt") {
                    reply.entry(&TTL, &HELLO_TXT_ATTR, fuser::Generation(0));
                    return;
                } else if u64::from(parent) == 1 && name.to_str() == Some("stats-per-thread") {
                    let content = self.stats_content();
                    let mut attr = STATS_PER_THREAD_ATTR;
                    attr.size = content.len() as u64;
                    // Must use zero TTL, otherwise previous size is cached.
                    reply.entry(&Duration::ZERO, &attr, fuser::Generation(0));
                    return;
                }

                reply.error(Errno::ENOENT);
                return;
            }
            Some(parent_handle) => {
                parent_handle.lookup_child(
                    req,
                    name,
                    reply
                );
            }
        }
    }

    fn create(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        flags: i32,
        reply: fuser::ReplyCreate,
    ) {
        self.assert_same_rights_no_ino(req);

        let Some(parent_handle)
            = self.inode_mapping.get_file_handler(&parent)
        else {
            println!("create: Inode {} is not inside a view.", parent.0);
            reply.error(Errno::EPERM);
            return;
        };

        parent_handle.create_child(req, name, mode, umask, flags, reply);
    }

    fn getattr(&self, req: &Request, ino: INodeNo, fh: Option<FileHandle>, reply: ReplyAttr) {
        match u64::from(ino) {
            2 => reply.attr(&TTL, &HELLO_TXT_ATTR),
            3 => {
                let content = self.stats_content();
                let mut attr = STATS_PER_THREAD_ATTR;
                attr.size = content.len() as u64;
                // Must use zero TTL, otherwise previous size is cached.
                reply.attr(&Duration::ZERO, &attr);
            },
            _ => {
                let Some(access_handle) = self.inode_mapping.get_file_handler(&ino) else {
                    println!("Inode {} not found in mapping.", ino.0);
                    reply.error(Errno::ENOENT);
                    return;
                };

                access_handle.getattr(req, ino, fh, reply);
            },
        }
    }

    fn setattr(
        &self,
        req: &Request,
        ino: INodeNo,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        size: Option<u64>,
        atime: Option<fuser::TimeOrNow>,
        mtime: Option<fuser::TimeOrNow>,
        ctime: Option<std::time::SystemTime>,
        fh: Option<FileHandle>,
        crtime: Option<std::time::SystemTime>, // only used in macos
        chgtime: Option<std::time::SystemTime>, // only used in macos
        bkuptime: Option<std::time::SystemTime>, // only used in macos
        flags: Option<fuser::BsdFileFlags>, // only used in macos
        reply: ReplyAttr,
    )
    {
        self.assert_same_rights(req, ino);

        let Some(access_handle) = self.inode_mapping.get_file_handler(&ino) else {
            println!("setattr: Inode {} is not inside a view.", ino.0);
            reply.error(Errno::EPERM);
            return;
        };

        access_handle.setattr(
            req,
            ino,
            mode,
            uid,
            gid,
            size,
            atime,
            mtime,
            ctime,
            fh,
            crtime,
            chgtime,
            bkuptime,
            flags,
            reply,
        );
    }

    fn open(
        &self,
        req: &Request,
        ino: INodeNo,
        flags: OpenFlags,
        reply: fuser::ReplyOpen,
    ) {
        self.assert_same_rights(req, ino);

        let Some(access_handle)
            = self.inode_mapping.get_file_handler(&ino)
        else {
            println!("open: Inode {} is not inside a view.", ino.0);
            reply.opened(FileHandle(0), FopenFlags::FOPEN_DIRECT_IO);
            return;
        };

        access_handle.open(req, flags, reply);
    }

    fn release(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        _flush: bool,
        reply: fuser::ReplyEmpty,
    ) {
        let open_files = self.open_files.clone();
        open_files.lock().unwrap().release(fh);
        reply.ok();
    }

    fn read(
        &self,
        req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        size: u32,
        flags: OpenFlags,
        lock_owner: Option<LockOwner>,
        reply: ReplyData,
    ) {
        self.assert_same_rights(req, ino);

        match self.inode_mapping.get_file_handler(&ino) {
            None => {
                println!("read: Inode {} is not inside a view.", ino.0);
                let thread_idx = THREAD_INDEX.with(|idx| match idx.get() {
                    Some(i) => i,
                    None => {
                        let new_idx = self.next_thread_index.fetch_add(1, Ordering::SeqCst);
                        idx.set(Some(new_idx));
                        new_idx
                    }
                });
                if thread_idx < self.reads_per_thread.len() {
                    self.reads_per_thread[thread_idx].fetch_add(1, Ordering::Relaxed);
                }
                if u64::from(ino) == 2 {
                    reply.data(&HELLO_TXT_CONTENT.as_bytes()[offset as usize..]);
                } else if u64::from(ino) == 3 {
                    let content = self.stats_content();
                    let bytes = content.as_bytes();
                    if offset as usize >= bytes.len() {
                        reply.data(&[]);
                    } else {
                        reply.data(&bytes[offset as usize..]);
                    }
                } else {
                    panic!("read: Inode {} is not handled in NoScope.", ino.0);
                }
            },
            Some(access_handle) => {
                access_handle.read(req, fh, offset, size, flags, lock_owner,  reply);
            },
        }
    }

    fn write(
        &self,
        req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        data: &[u8],
        write_flags: WriteFlags,
        open_flags: OpenFlags,
        lock_owner: Option<LockOwner>,
        reply: fuser::ReplyWrite,
    ) {
        if !write_flags.contains(WriteFlags::FUSE_WRITE_CACHE) {
            self.assert_same_rights(req, ino);
        }

        let Some(access_handle) = self.inode_mapping.get_file_handler(&ino) else {
            // Static files are read-only, so we don't allow writes to them
            reply.error(Errno::EPERM);
            return;
        };

        access_handle.write(req, fh, offset, data, write_flags, open_flags, lock_owner, reply);
    }

    fn readdir(
        &self,
        req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        reply: ReplyDirectory,
    ) {
        self.assert_same_rights(req, ino);

        if let Some(access_handle) = self.inode_mapping.get_file_handler(&ino) {
            return access_handle.readdir(req, ino, _fh, offset, reply);
        }

        reply.error(Errno::ENOENT);
    }

    fn unlink(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        reply: ReplyEmpty,
    ) {
        self.assert_same_rights(req, parent);

        let Some(parent_access_handle) =
            self.inode_mapping.get_file_handler(&parent)
        else {
            // outside of views, we do not support unlink.
            reply.error(Errno::ENOTSUP);
            return;
        };

        parent_access_handle.unlink_child(req, name, reply);
    }

    fn mkdir(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        reply: ReplyEntry,
    ) {
        self.assert_same_rights(req, parent);

        let Some(parent_access_handle) =
            self.inode_mapping.get_file_handler(&parent)
        else {
            // outside of views, we do not support mkdir.
            reply.error(Errno::ENOTSUP);
            return;
        };

        parent_access_handle.mkdir(req, name, mode, umask, reply);
    }

    fn link(
        &self,
        req: &Request,
        ino: INodeNo,
        newparent: INodeNo,
        newname: &OsStr,
        reply: ReplyEntry,
    ) {
        self.assert_same_rights(req, ino);

        let (fh, newparent_fh) = match self.get_fh_in_same_view(ino, newparent) {
            Ok(value) => value,
            Err(errno) => {
                reply.error(errno);
                return;
            }
        };

        let res
            = passthrough_link(&fh, &newparent_fh, newname);

        fh.view.process_action(
            Action::Hardlink {
                file: fh.lower_id(),
                new_location: newparent_fh.child_location(newname),
                result: nix_res_to_i32_result(res.op_res()),
            }
        );

        match res {
            OpResultWithAdditionalStat::OpSucceeded(
                stat_res
            ) => {
                let stat = self.expect_success(stat_res, "stat");
                let attr = stat_to_fuser_stat(&ino, &stat);
                reply.entry(&TTL, &attr, fuser::Generation(0));
            }
            OpResultWithAdditionalStat::OpError(errno) => {
                reply.error(Errno::from_i32(errno as i32));
                return;
            }
        }
    }

    fn rename(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        newparent: INodeNo,
        newname: &OsStr,
        flags: RenameFlags,
        reply: ReplyEmpty,
    ) {
        self.assert_same_rights(req, parent);

        let (parent_fh, newparent_fh)
            = match self.get_fh_in_same_view(parent, newparent) {
                Ok(value) => value,
                Err(errno) => {
                    reply.error(errno);
                    return;
                }
            };

        let res = passthrough_rename(&parent_fh, &newparent_fh, name, newname, flags);

        parent_fh.view.process_action(
            Action::Rename {
                old_location: parent_fh.child_location(name),
                new_location: newparent_fh.child_location(newname),
                result: nix_res_to_i32_result(res),
            }
        );

        match res {
            Ok(_) => reply.ok(),
            Err(errno) => reply.error(Errno::from_i32(errno as i32)),
        }
    }

    fn rmdir(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        reply: ReplyEmpty,
    ) {
        self.assert_same_rights(req, parent);

        let Some(parent_fh) = self.get_passthrough_fh(parent) else {
            reply.error(Errno::ENOTSUP);
            return;
        };

        let res = passthrough_rmdir(&parent_fh, name);

        parent_fh.view.process_action(
            Action::RemoveDirectory {
                location: parent_fh.child_location(name),
                result: nix_res_to_i32_result(res),
            }
        );

        match res {
            Ok(_) => reply.ok(),
            Err(errno) => reply.error(Errno::from_i32(errno as i32)),
        }
    }

    fn readlink(
        &self,
        req: &Request,
        ino: INodeNo,
        reply: ReplyData
    ) {
        self.assert_same_rights(req, ino);

        let Some(fh) = self.get_passthrough_fh(ino) else {
            reply.error(Errno::ENOTSUP);
            return;
        };

        let res = passthrough_readlink(&fh);

        fh.view.process_action(
            Action::ReadSymbolicLink {
                file: fh.lower_id(),
                result: nix_res_to_i32_result(res.clone()).map(|s| name_to_string(&s)),
            }
        );

        match res {
            Ok(target) => reply.data(target.as_bytes()),
            Err(errno) => reply.error(Errno::from_i32(errno as i32)),
        };
    }

    fn symlink(
        &self,
        req: &Request,
        parent: INodeNo,
        link_name: &OsStr,
        target: &Path,
        reply: ReplyEntry,
    ) {
        self.assert_same_rights(req, parent);

        let Some(parent_fh) = self.get_passthrough_fh(parent) else {
            reply.error(Errno::ENOTSUP);
            return;
        };

        let res = passthrough_symlink(target, &parent_fh, link_name);

        parent_fh.view.process_action(
            Action::CreateSymbolicLink {
                location: parent_fh.child_location(link_name),
                target: target.to_path_buf(),
                result: self.op_stat_res_to_res_with_lower_id(&res),
            }
        );

        match res {
            OpResultWithAdditionalStat::OpSucceeded(stat_res) => {
                let stat = self.expect_success(stat_res, "symlink()->stat()");

                let lower_id = &LowerInodeId::from_stat_result(&stat);
                // TODO: actually, we most likely will never need a path_fd to this...
                //       We should check this and potentially rework?
                // TODO: If we need a path fd, we should put it into passthrough_symlink,
                //       since it could be racy otherwise, since the parent_fh.file lock
                //       is not held here anymore.
                let maybe_path_fd = parent_fh.with_path_fd(|parent_fd| {
                    nix::fcntl::openat(
                        parent_fd.as_fd(),
                        link_name,
                        OFlag::O_PATH | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW,
                        Mode::empty()
                    )
                });

                let path_fd = self.expect_success(maybe_path_fd, "symlink()->openat()");

                let symlink_fh =parent_fh.view.ensure_child_handler(path_fd, lower_id);

                let attr = stat_to_fuser_stat(&symlink_fh.ino(), &stat);
                reply.entry(&TTL, &attr, fuser::Generation(0));
            }
            OpResultWithAdditionalStat::OpError(errno) => {
                reply.error(Errno::from_i32(errno as i32))
            }
        }
    }

    fn mknod(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        rdev: u32,
        reply: ReplyEntry,
    ) {
        self.assert_same_rights(req, parent);

        let Some(parent_fh) = self.get_passthrough_fh(parent) else {
            reply.error(Errno::ENOTSUP);
            return;
        };

        let kind_sflag = SFlag::from_bits_truncate(mode);

        let res = passthrough_mknod(&parent_fh, name, kind_sflag, mode, umask, rdev);

        parent_fh.view.process_action(
            Action::MakeNode {
                location: parent_fh.child_location(name),
                kind: mode_to_fuser_kind(mode),
                result: self.op_stat_res_to_res_with_lower_id(&res),
            }
        );

        match res {
            OpResultWithAdditionalStat::OpSucceeded(stat_res) => {
                let stat = self.expect_success(stat_res, "mknod()->stat()");

                let lower_id = &LowerInodeId::from_stat_result(&stat);
                // TODO: actually, we most likely will never need a path_fd to this (in some cases?)...
                //       We should check this and potentially rework?
                // TODO: If we need a path fd, we should put it into passthrough_mknod,
                //       since it could be racy otherwise, since the parent_fh.file lock
                //       is not held here anymore.
                let maybe_path_fd = parent_fh.with_path_fd(|parent_fd| {
                    nix::fcntl::openat(
                        parent_fd.as_fd(),
                        name,
                        OFlag::O_PATH | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW,
                        Mode::empty()
                    )
                });

                let path_fd = self.expect_success(maybe_path_fd, "mknod()->openat()");

                let mknod_fh =parent_fh.view.ensure_child_handler(path_fd, lower_id);

                let attr = stat_to_fuser_stat(&mknod_fh.ino(), &stat); // TODO: Replace INodeNo(0) with actual inode number if available
                reply.entry(&TTL, &attr, fuser::Generation(0));
            }

            OpResultWithAdditionalStat::OpError(errno) => {
                reply.error(Errno::from_i32(errno as i32))
            }
        }
    }

    fn fsync(
        &self,
        req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        datasync: bool,
        reply: ReplyEmpty,
    ) {
        self.assert_same_rights(req, ino);

        let open_files_lock = self.open_files.lock().unwrap();

        let Some(fd) = open_files_lock.get(fh) else {
            reply.error(Errno::EBADF);
            return;
        };

        drop(open_files_lock);

        let res = passthrough_fsync(fd.as_fd(), datasync);

        let fh = self.expect_passthrough_fh(ino);
        fh.view.process_action(
            Action::SyncFile {
                file: fh.lower_id()
            }
        );

        match res {
            Ok(_) => reply.ok(),
            Err(errno) => reply.error(Errno::from_i32(errno as i32)),
        }

    }
}
