
use std::ffi::OsString;
use std::os::fd::AsFd;
use std::os::fd::AsRawFd;
use std::os::fd::BorrowedFd;
use std::os::fd::OwnedFd;
use std::path::Path;
use std::ptr;
use std::sync::Arc;
use std::sync::Mutex;

use fuser::FileAttr;
use fuser::FileHandle;
use fuser::FileType;
use fuser::FopenFlags;
use fuser::INodeNo;

use fuser::RenameFlags;
use fuser::ReplyAttr;
use nix::dir::Dir;
use nix::fcntl::AtFlags;
use nix::fcntl::OFlag;
use nix::libc;
use nix::libc::mode_t;
use nix::sys::stat;
use nix::sys::stat::Mode;
use nix::sys::stat::SFlag;
use nix::unistd::Gid;
use nix::unistd::Uid;
use nix::unistd::UnlinkatFlags;
use nix::unistd::fchownat;
use nix::unistd::ftruncate;

use crate::lower::context::FileData;
use crate::lower::fs::stat_to_fuser_stat;
use crate::lower::view::View;
use crate::basic_types::Location;

use crate::action::Action;
use crate::action::LookupOkResult;
use crate::basic_types::LowerInodeId;
use crate::helper::maybe_timeornow_to_timespec;
use crate::lower::fs::TTL;
use crate::lower::fs::mode_to_fuser_kind;
use crate::lower::file_handler::FileHandler;
use crate::lower::file_types::static_dir::GetAttr;

use fuser::{Request, ReplyEntry};
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use fuser::Errno;
use nix::errno::Errno as NixErrno;

pub fn name_to_string(name: &OsStr) -> String {
    name.to_string_lossy().to_string()
}

fn open_path_fd(source_fd: &OwnedFd) -> nix::Result<OwnedFd> {
    let path = format!("/proc/self/fd/{}", source_fd.as_raw_fd());
    nix::fcntl::open(
        path.as_str(),
        OFlag::O_PATH | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
}

fn open_owned_fd(
    fd: &OwnedFd,
    oflag: OFlag,
    mode: Mode
) -> nix::Result<OwnedFd> {
    let path = format!("/proc/self/fd/{}", fd.as_raw_fd());
    // Remove O_NOFOLLOW from the flags, because proc/self/fd is always a link
    let oflag = oflag & !OFlag::O_NOFOLLOW;

    let result = nix::fcntl::open(
        path.as_str(),
        oflag | OFlag::O_CLOEXEC,
        mode,
    );
    result
}

#[derive(Clone)]
pub struct PassthroughFile {
    ino: INodeNo,
    file: Arc<FileData>,
    pub view: Arc<View>,
}

impl PassthroughFile {
    pub fn new(
        ino: INodeNo,
        file: Arc<FileData>,
        view: Arc<View>,
    ) -> Self {
        Self {
            file: file,
            ino: ino,
            view: view,
        }
    }

    // with_path_fd() allows to perform short operations on the path fd
    // without cloning the fd. This is useful for operations like fstat,
    // where we don't need to keep the fd open after the operation.
    // It should be be used rarely, because it holds a lock on the mapping
    // for the duration of the operation, which can block other threads from
    // accessing the mapping. Furthermore, it is noted that the fd only has
    // O_PATH, so it cannot be used for operations that require read/write
    // access to the file, like reading or writing.
    pub fn with_path_fd<F, R>(&self, f: F) -> R
    where
        F: FnOnce(&OwnedFd) -> R,
    {
        let fd = self.file.fd.lock().unwrap();
        f(&fd)
    }

    fn resolve_child_inode(
        &self,
        name: &OsStr
    ) -> Result<(INodeNo, stat::FileStat), String> {
        let res: Result<_, NixErrno> = self.with_path_fd(|parent_fd| {
            let path_fd = nix::fcntl::openat(
                parent_fd.as_fd(),
                name,
                OFlag::O_PATH | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW,
                Mode::empty()
            )?;

            let stat = nix::sys::stat::fstat(&path_fd)?;

            Ok((path_fd, stat))
        });

        let Ok((path_fd, stat)) = res else {
            self.view.process_action(
                Action::Lookup {
                    location: self.child_location(name),
                    result: Err(())
                }
            );
            return Err("Failed to open child path fd".to_string());
        };

        let lower_id = LowerInodeId::from_stat_result(&stat);

        let child_handler
            = self.view.ensure_child_handler(
                path_fd,
                &lower_id
            );
        let ino = child_handler.ino;

        let file_type = mode_to_fuser_kind(stat.st_mode);

        self.view.process_action(
            Action::Lookup {
                location: self.child_location(name),
                result: Ok(LookupOkResult { lower_id, file_type })
            }
        );

        Ok((ino, stat))
    }

    pub fn get_attr_handler(&self) -> SimpleInodeAccessHandleGetAttr {
        SimpleInodeAccessHandleGetAttr {
            fd: self.file.fd.clone(),
        }
    }

    pub fn child_location(&self, name: &OsStr) -> Location<LowerInodeId> {
        Location {
            parent: self.file.lower_id.clone(),
            name: name_to_string(name)
        }
    }

    pub fn lower_id(&self) -> LowerInodeId {
        self.file.lower_id.clone()
    }

    pub fn ino(&self) -> INodeNo {
        self.ino
    }
}

impl FileHandler for PassthroughFile {

    fn lookup_child(
        &self,
        _req: &Request,
        name: &OsStr,
        reply: ReplyEntry
    ) {
        let Ok((fuse_ino, stat_result))
            = self.resolve_child_inode(
                &name
            )
        else {
            reply.error(Errno::ENOENT);
            return;
        };

        let fuser_stat = stat_to_fuser_stat(
            &fuse_ino, &stat_result);
        reply.entry(&TTL, &fuser_stat, fuser::Generation(0));
    }

    fn readdir(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: fuser::FileHandle,
        offset: u64,
        mut reply: fuser::ReplyDirectory,
    )
    {
        let mut offset_of_next_entry = offset + 1;

        if offset < 2 {
            let entries = vec![
                (ino.0, FileType::Directory, "."),
                (1, FileType::Directory, ".."),
            ];

            for entry in entries.into_iter().skip(offset as usize) {
                if reply.add(INodeNo(entry.0), offset_of_next_entry, entry.1, entry.2) {
                    break;
                }
                offset_of_next_entry += 1;
            }
        }

        let fd_lock = self.file.fd.lock().unwrap();
        let maybe_fd = open_owned_fd(
            &fd_lock,
            OFlag::O_DIRECTORY, Mode::empty()
        );
        drop(fd_lock);

        let dir_fd1 = match maybe_fd {
            Ok(fd) => fd,
            Err(e) => {
                println!("readdir: Failed to open inode {}: {}", ino.0, e);
                reply.error(Errno::from_i32(e as i32));
                return;
            }
        };

        let mut dir = Dir::from_fd(dir_fd1).expect("Failed to create Dir from fd");

        // Skip the first two entries (".", "..") a few lines ahead
        // if offset is 0 or 1
        for res_entry in dir.iter().skip(offset as usize) {
            let entry = res_entry.unwrap();
            let name_c_str = entry.file_name();
            let name = OsStr::from_bytes(name_c_str.to_bytes());

            if name == "." || name == ".." {
                continue;
            }

            let (fuse_ino, stat_result)
                = self.resolve_child_inode(
                    name
                  )
                  .expect("Failed to resolve child inode.");

            let fuser_kind = mode_to_fuser_kind(stat_result.st_mode);

            if reply.add(fuse_ino, offset_of_next_entry as u64,
                         fuser_kind, name) {
                break;
            }
            offset_of_next_entry += 1;
        }

        self.view.process_action(Action::DirListing { dir: self.file.lower_id.clone() });

        reply.ok();
    }

    fn create_child(
        &self,
        _req: &Request,
        name: &OsStr,
        mode: u32,
        umask: u32,
        flags: i32,
        reply: fuser::ReplyCreate,
    ) {
        let oflag = OFlag::from_bits_truncate(flags);
        let mode = Mode::from_bits_truncate(mode & !umask);

        let openat_result
            = self.with_path_fd(|parent_fd| {
            nix::fcntl::openat(
                parent_fd.as_fd(),
                name,
                oflag | OFlag::O_CREAT | OFlag::O_CLOEXEC | OFlag::O_EXCL,
                mode
            )
        });

        let fd = match openat_result {
            Ok(fd) => fd,
            Err(e) => {
                self.view.process_action(
                    Action::Create {
                        location: self.child_location(name),
                        result: Err(e as i32)
                    }
                );
                reply.error(Errno::from_i32(e as i32));
                return;
            }
        };

        let maybe_stat_result = nix::sys::stat::fstat(&fd);

        let stat_result = match maybe_stat_result {
            Ok(stat) => stat,
            Err(err) => {
                println!("create: Failed to stat child: {}", err);
                reply.error(Errno::from_i32(err as i32));
                return;
            },
        };

        let lower_id = LowerInodeId::from_stat_result(&stat_result);

        let path_fd = match open_path_fd(&fd) {
            Ok(path) => path,
            Err(err) => {
                println!("create: Failed to open path fd: {}", err);
                reply.error(Errno::from_i32(err as i32));
                return;
            }
        };

        let child_handler: Arc<PassthroughFile>
            = self.view.ensure_child_handler(
                path_fd,
                &lower_id
            );
        let ino = child_handler.ino;

        let open_files = self.view.open_files.clone();
        let fh = open_files.lock().unwrap().insert(fd);

        self.view.process_action(
            Action::Create {
                location: self.child_location(name),
                result: Ok(lower_id)
            }
        );

        let fuser_stat = stat_to_fuser_stat(&ino, &stat_result);
        reply.created(
            &TTL,
            &fuser_stat,
            fuser::Generation(0),
            fh,
            FopenFlags::FOPEN_DIRECT_IO
        );
    }

    fn unlink_child(
        &self,
        _req: &Request,
        name: &OsStr,
        reply: fuser::ReplyEmpty,
    ) {
        let result = self.with_path_fd(|dirfd| {
            nix::unistd::unlinkat(
                dirfd,
                name,
                nix::unistd::UnlinkatFlags::NoRemoveDir
            )
        });

        match result {
            Ok(()) => {
                self.view.process_action(
                    Action::Unlink {
                        location: self.child_location(name),
                        result: Ok(())
                    }
                );
                reply.ok();
            },
            Err(errno) => {
                self.view.process_action(
                    Action::Unlink {
                        location: self.child_location(name),
                        result: Err(errno as i32)
                    }
                );
                reply.error(Errno::from_i32(errno as i32));
            }
        }
    }

    fn open(
        &self,
        _req: &Request,
        flags: fuser::OpenFlags,
        reply: fuser::ReplyOpen,
    ) {
        let open_flags = OFlag::from_bits_truncate(flags.0);
        let file_lock = self.file.fd.lock().unwrap();
        let res
            = open_owned_fd(&file_lock, open_flags, Mode::empty());

        let owned_fd = match res {
            Ok(fd) => fd,
            Err(e) => {
                reply.error(Errno::from_i32(e as i32));
                panic!("HANDLE THIS WITH ACTION");
            }
        };

        let open_files = self.view.open_files.clone();
        let file_handle = open_files.lock().unwrap().insert(owned_fd);

        reply.opened(file_handle, FopenFlags::FOPEN_DIRECT_IO);
    }

    fn read(
        &self,
        _req: &Request,
        fh: fuser::FileHandle,
        offset: u64,
        size: u32,
        _flags: fuser::OpenFlags,
        _lock_owner: Option<fuser::LockOwner>,
        reply: fuser::ReplyData,
    ) {
        let open_files = self.view.open_files.clone();
        let maybe_fd = open_files.lock().unwrap().get(fh);

        let Some(fd) = maybe_fd else {
            println!("read: File handle {} not found in open files.", fh.0);
            reply.error(Errno::EBADF);
            return;
        };

        // read the data into a buffer and return it
        let mut buf = vec![0u8; size as usize];
        let res = nix::sys::uio::pread(
            fd.as_fd(), &mut buf, offset as i64);

        self.view.process_action(Action::Read { file: self.file.lower_id.clone() });

        match res {
            Ok(n) => {
                reply.data(&buf[..n]);
            }
            Err(e) => {
                println!("read: Failed to pread: {}", e);
                reply.error(Errno::from_i32(-(e as i32)));
            }
        }
    }

    fn write(
        &self,
        _req: &Request,
        fh: fuser::FileHandle,
        offset: u64,
        data: &[u8],
        _write_flags: fuser::WriteFlags, // TODO: incorporate
        _open_flags: fuser::OpenFlags,
        _lock_owner: Option<fuser::LockOwner>,
        reply: fuser::ReplyWrite,
    ) {
        let open_files = self.view.open_files.clone();
        let maybe_fd = open_files.lock().unwrap().get(fh);

        let Some(fd) = maybe_fd else {
            println!("write: File handle {} not found in open files.", fh.0);
            reply.error(Errno::EBADF);
            return;
        };

        // write the data from the buffer
        let res = nix::sys::uio::pwrite(
            fd.as_fd(), data, offset as i64);

        match res {
            Ok(n) => {
                reply.written(n as u32);

                self.view.process_action(Action::Write { file: self.file.lower_id.clone() });
            }
            Err(e) => {
                println!("write: Failed to pwrite: {}", e);
                reply.error(Errno::from_i32(e as i32));
            }
        }
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<fuser::FileHandle>, reply: ReplyAttr) {
        let res 
            = self.with_path_fd(|fd| {
            nix::sys::stat::fstat(fd)
        });

        let Ok(stat) = res else {
            reply.error(Errno::ENOENT);
            return;
        };

        // TODO: Action missing

        let fuser_stat = stat_to_fuser_stat(&ino, &stat);
        reply.attr(&TTL, &fuser_stat);
    }

    fn setattr(
        &self,
        _req: &Request,
        ino: INodeNo,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        size: Option<u64>,
        atime: Option<fuser::TimeOrNow>,
        mtime: Option<fuser::TimeOrNow>,
        _ctime: Option<std::time::SystemTime>,
        _fh: Option<FileHandle>,
        _crtime: Option<std::time::SystemTime>, // only used in macos
        _chgtime: Option<std::time::SystemTime>, // only used in macos
        _bkuptime: Option<std::time::SystemTime>, // only used in macos
        _flags: Option<fuser::BsdFileFlags>, // only used in macos
        reply: ReplyAttr,
    ) {
        let fd_lock = self.file.fd.lock().unwrap();
        let fd = fd_lock.as_fd();

        // chmod
        if let Some(mode) = mode {
            // We use a libc call here because nix does not provide a fchmodat()
            // wrapper that allows us to specify AT_EMPTY_PATH flag.
            let atflags = AtFlags::AT_SYMLINK_NOFOLLOW | AtFlags::AT_EMPTY_PATH;
            let result = unsafe {
                let res = libc::fchmodat(
                    fd.as_fd().as_raw_fd(),
                    c"".as_ptr(),
                    mode as mode_t,
                    atflags.bits(),
                );

                if res == 0 {
                    Ok(())
                } else {
                    Err(nix::errno::Errno::last())
                }
            };

            if let Err(e) = result {
                println!("setattr: Failed to chmod inode {}: {}", ino.0, e);
                reply.error(Errno::from_i32(e as i32));
                panic!("HANDLE THIS WITH ACTION");
            }

        }

        // chown
        if uid.is_some() || gid.is_some() {

            let atflags = AtFlags::AT_SYMLINK_NOFOLLOW | AtFlags::AT_EMPTY_PATH;
            let result = fchownat(
                fd.as_fd(),
                "",
                uid.map(|u| Uid::from_raw(u)),
                gid.map(|g| Gid::from_raw(g)),
                atflags,
            );

            if let Err(e) = result {
                println!("setattr: Failed to chown inode {}: {}", ino.0, e);
                reply.error(Errno::from_i32(e as i32));
                panic!("HANDLE THIS WITH ACTION");
            }
        }

        // futimens
        if atime.is_some() || mtime.is_some() {
            // nix does not allow AT_EMPTY_PATH
            let result = unsafe {
                let atime = maybe_timeornow_to_timespec(atime);
                let mtime = maybe_timeornow_to_timespec(mtime);

                let times: [libc::timespec; 2] = [*atime.as_ref(), *mtime.as_ref()];

                let raw_res = libc::utimensat(
                    fd.as_fd().as_raw_fd(),
                    c"".as_ptr(),
                    &times[0],
                    AtFlags::AT_SYMLINK_NOFOLLOW.bits() | AtFlags::AT_EMPTY_PATH.bits(),
                );
                if raw_res == 0 {
                    Ok(())
                } else {
                    Err(nix::errno::Errno::last())
                }
            };

            if let Err(e) = result {
                println!("setattr: Failed to futimens inode {}: {}", ino.0, e);
                reply.error(Errno::from_i32(e as i32));
                panic!("HANDLE THIS WITH ACTION");
            }
        }

        // ftruncate
        if let Some(size) = size {
            let maybe_writable_fd
                = open_owned_fd(
                    &fd_lock,
                    nix::fcntl::OFlag::O_WRONLY,
                    Mode::empty()
                );

            let writable_fd =match maybe_writable_fd {
                Ok(fd) => fd,
                Err(e) => {
                    println!("setattr: Failed to open writable fd for inode {}: {}", ino.0, e);
                    reply.error(Errno::from_i32(e as i32));
                    panic!("HANDLE THIS WITH ACTION");
                }
            };

            let size: i64 = match size.try_into() {
                Ok(s) => s,
                Err(_) => {
                    println!("setattr: Failed to convert size for inode {}", ino.0);
                    reply.error(Errno::EINVAL);
                    panic!("HANDLE THIS WITH ACTION");
                }
            };
            let result = ftruncate(
                writable_fd.as_fd(), size);
            if let Err(e) = result {
                println!("setattr: Failed to ftruncate inode {}: {}", ino.0, e);
                reply.error(Errno::from_i32(e as i32));
                panic!("HANDLE THIS WITH ACTION");
            }

        }

        let maybe_stat_result = nix::sys::stat::fstat(&fd);
        let stat_result = match maybe_stat_result {
            Ok(stat) => stat,
            Err(e) => {
                println!("setattr: Failed to fstat inode {}: {}", ino.0, e);
                reply.error(Errno::from_i32(e as i32));
                panic!("HANDLE THIS WITH ACTION");
            }
        };

        self.view.process_action(
            Action::SetAttributes { file: self.file.lower_id.clone() }
        );

        let fuser_stat = stat_to_fuser_stat(&ino, &stat_result);
        reply.attr(&TTL, &fuser_stat);
    }

    fn mkdir(
        &self,
        _req: &Request,
        name: &OsStr,
        mode: u32,
        umask: u32,
        reply: ReplyEntry,
    ) {
        let mode = Mode::from_bits_truncate(mode & !umask); 

        let res: Result<_, NixErrno>
            = self.with_path_fd(|fd| {
            nix::sys::stat::mkdirat(fd, name, mode)?;

            let path_fd = nix::fcntl::openat(
                fd.as_fd(),
                name,
                OFlag::O_PATH | OFlag::O_CLOEXEC,
                Mode::empty()
            )?;

            let stat = nix::sys::stat::fstat(&path_fd)?;

            Ok((path_fd, stat))
        });

        let (path_fd, stat) = match res {
            Ok((path_fd, stat)) => (path_fd, stat),
            Err(e) => {
                self.view.process_action(
                    Action::MakeDirectory { 
                        location: self.child_location(name),
                        result: Err(e as i32),
                    }
                );

                reply.error(Errno::from_i32(e as i32));
                return;
            }
        };

        let lower_id = LowerInodeId::from_stat_result(&stat);

        let child_handler
            = self.view.ensure_child_handler(
                path_fd,
                &lower_id
            );
        let ino = child_handler.ino;

        self.view.process_action(
            Action::MakeDirectory { 
                location: self.child_location(name),
                result: Ok(lower_id)
            }
        );

        let attr = stat_to_fuser_stat(&ino, &stat);

        reply.entry(&TTL, &attr, fuser::Generation(0));
    }

    fn as_passthrough(&self) -> Option<&PassthroughFile> {
        Some(self)
    }
}

pub struct SimpleInodeAccessHandleGetAttr {
    fd: Arc<Mutex<OwnedFd>>
}

impl GetAttr for SimpleInodeAccessHandleGetAttr {
    fn get_attr(&self, ino: INodeNo) -> Result<FileAttr, Errno> {
        let fd = self.fd.lock().unwrap();
        let stat_result = nix::sys::stat::fstat(&*fd);
        let stat = match stat_result {
            Ok(stat) => stat,
            Err(_) => {
                // TODO: pass error code?
                return Err(Errno::ENOENT);
            }
        };

        let fuser_stat = stat_to_fuser_stat(
            &ino, &stat);

        Ok(fuser_stat)
    }
}

pub type NixResult<T> = Result<T, NixErrno>;

pub enum OpResultWithAdditionalStat {
    OpError(NixErrno),
    OpSucceeded(NixResult<libc::stat>),
}

impl OpResultWithAdditionalStat {
    pub fn op_res(&self) -> NixResult<()> {
        match self {
            OpResultWithAdditionalStat::OpSucceeded(_) => Ok(()),
            OpResultWithAdditionalStat::OpError(errno)
                => Err(errno.to_owned()),
        }
    }
}

pub fn passthrough_link(
    fh: &Arc<PassthroughFile>,
    newparent_fh: &Arc<PassthroughFile>,
    newname: &OsStr
) -> OpResultWithAdditionalStat {
    fh.with_path_fd(|fd| {
        newparent_fh.with_path_fd(|newparent_fd| {
            let link_res = nix::unistd::linkat(
                fd,
                "",
                newparent_fd,
                newname,
                AtFlags::AT_EMPTY_PATH
            );

            if let Err(err) = link_res {
                return OpResultWithAdditionalStat::OpError(err);
            }

            let stat_res: Result<libc::stat, NixErrno>
                = nix::sys::stat::fstat(fd);

            OpResultWithAdditionalStat::OpSucceeded(stat_res)
        })
    })
}

pub fn passthrough_rename(
    parent_fh: &Arc<PassthroughFile>,
    newparent_fh: &Arc<PassthroughFile>,
    name: &OsStr,
    newname: &OsStr,
    flags: RenameFlags
) -> NixResult<()> {
    let flags_conv = nix::fcntl::RenameFlags::from_bits_truncate(flags.bits());

    let parent_fd = parent_fh.file.fd.lock().unwrap();

    // Lock has to be taken only once, so we divide the cases here
    let same_parent = ptr::eq(parent_fh.file.as_ref(), newparent_fh.file.as_ref());

    return match same_parent {
        true => {
            nix::fcntl::renameat2(
                &parent_fd.as_fd(),
                name,
                &parent_fd.as_fd(),
                newname,
                flags_conv
            )
        }
        false => {
            let newparent_fd = newparent_fh.file.fd.lock().unwrap();

            nix::fcntl::renameat2(
                &parent_fd.as_fd(),
                name,
                &newparent_fd.as_fd(),
                newname,
                flags_conv
            )
        }
    }
}

pub fn passthrough_rmdir(
    parent_fh: &Arc<PassthroughFile>,
    name: &OsStr
) -> NixResult<()> {
    let parent_fd = parent_fh.file.fd.lock().unwrap();

    nix::unistd::unlinkat(
        &parent_fd.as_fd(),
        name,
        UnlinkatFlags::RemoveDir
    )
}

pub fn passthrough_readlink(
    fh: &Arc<PassthroughFile>
) -> NixResult<OsString> {
    fh.with_path_fd(|fd| {
        nix::fcntl::readlinkat(
            fd,
            ""
        )
    })
}

pub fn passthrough_symlink(
    target: &Path,
    parent_fh: &Arc<PassthroughFile>,
    link_name: &OsStr
) -> OpResultWithAdditionalStat {
    parent_fh.with_path_fd(|parent_fd| {
        let link_res = nix::unistd::symlinkat(
            target,
            parent_fd,
            link_name
        );

        if let Err(err) = link_res {
            return OpResultWithAdditionalStat::OpError(err);
        }

        let stat_res: Result<libc::stat, NixErrno>
            = nix::sys::stat::fstatat(
                parent_fd,
                link_name,
                AtFlags::AT_SYMLINK_NOFOLLOW
            );

        OpResultWithAdditionalStat::OpSucceeded(stat_res)
    })
}

pub fn passthrough_mknod(
    parent_fh: &Arc<PassthroughFile>,
    name: &OsStr,
    kind: SFlag,
    mode: u32,
    umask: u32,
    rdev: u32
) -> OpResultWithAdditionalStat {
    parent_fh.with_path_fd(|parent_fd| {
        let perm = Mode::from_bits_truncate(mode & !umask);

        let mknod_res = nix::sys::stat::mknodat(
            parent_fd,
            name,
            kind,
            perm,
            rdev as u64
        );

        if let Err(err) = mknod_res {
            return OpResultWithAdditionalStat::OpError(err);
        }

        let stat_res: Result<libc::stat, NixErrno>
            = nix::sys::stat::fstatat(
                parent_fd,
                name,
                AtFlags::AT_SYMLINK_NOFOLLOW
            );

        OpResultWithAdditionalStat::OpSucceeded(stat_res)
    })
}

pub fn passthrough_fsync(
    fd: BorrowedFd,
    datasync: bool
) -> NixResult<()> {
    if datasync {
        nix::unistd::fdatasync(&fd)
    } else {
        nix::unistd::fsync(&fd)
    }
}