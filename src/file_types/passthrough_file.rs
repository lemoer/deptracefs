
use std::os::fd::AsFd;
use std::os::fd::AsRawFd;
use std::os::fd::OwnedFd;
use std::sync::Arc;
use std::sync::Mutex;

use fuser::FileAttr;
use fuser::FileHandle;
use fuser::FileType;
use fuser::FopenFlags;
use fuser::INodeNo;

use fuser::ReplyAttr;
use nix::dir::Dir;
use nix::fcntl::AtFlags;
use nix::fcntl::OFlag;
use nix::libc;
use nix::libc::mode_t;
use nix::sys::stat;
use nix::sys::stat::Mode;
use nix::sys::stat::futimens;
use nix::unistd::Gid;
use nix::unistd::Uid;
use nix::unistd::fchownat;
use nix::unistd::ftruncate;

use crate::FileData;
use crate::GlobalContext;
use crate::View;
use crate::ViewMapper;
use crate::basic_types::Location;

use crate::fs::TTL;
use crate::fs::stat_to_fuser_kind;
use crate::fs::stat_to_fuser_stat;
use crate::helper::maybe_timeornow_to_timespec;
use crate::open_files::OpenFiles;
use crate::inode_mapping::PassthroughMapping;
use crate::fs::LowerInodeId;
use crate::action::{Action, LookupOkResult};
use crate::file_handler::FileHandler;
use crate::logger::MyLogger;
use crate::file_types::static_dir::GetAttr;

use fuser::{Request, ReplyEntry};
use std::ffi::OsStr;
use fuser::Errno;
use nix::errno::Errno as NixErrno;

pub trait Logger {
    fn log_action(&self, view: &View, action: Action<LowerInodeId>);
}

fn open_path_fd(source_fd: &OwnedFd) -> nix::Result<OwnedFd> {
    let path = format!("/proc/self/fd/{}", source_fd.as_raw_fd());
    nix::fcntl::open(
        path.as_str(),
        OFlag::O_PATH | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
}

#[derive(Clone)]
pub struct PassthroughFile {
    ino: INodeNo,
    file: Arc<FileData>,
    view: Arc<View>,
    global_ctx: Arc<GlobalContext>,
    logger: Arc<Mutex<MyLogger>>,
    inode_mapping: Arc<ViewMapper>,
    open_files: Arc<Mutex<OpenFiles>>
}

impl PassthroughFile {
    pub fn new(
        ino: INodeNo,
        file: Arc<FileData>,
        view: Arc<View>,
        global_ctx: Arc<GlobalContext>,
        logger: Arc<Mutex<MyLogger>>,
        inode_mapping: Arc<ViewMapper>,
        open_files: Arc<Mutex<OpenFiles>>
    ) -> Self {
        Self {
            file: file,
            ino: ino,
            view: view,
            global_ctx: global_ctx,
            logger: logger,
            inode_mapping: inode_mapping,
            open_files: open_files,
        }
    }
}

fn name_to_string(name: &OsStr) -> String {
    name.to_string_lossy().to_string()
}

impl PassthroughFile {
    fn open_owned_fd(
        &self,
        oflag: OFlag,
        mode: Mode
    ) -> nix::Result<OwnedFd> {
        let fd = self.file.fd.lock().unwrap();
        let path = format!("/proc/self/fd/{}", fd.as_raw_fd());

        let result = nix::fcntl::open(
            path.as_str(),
            oflag | OFlag::O_CLOEXEC,
            mode,
        );
        result
    }

    // with_path_fd() allows to perform short operations on the path fd
    // without cloning the fd. This is useful for operations like fstat,
    // where we don't need to keep the fd open after the operation.
    // It should be be used rarely, because it holds a lock on the mapping
    // for the duration of the operation, which can block other threads from
    // accessing the mapping. Furthermore, it is noted that the fd only has
    // O_PATH, so it cannot be used for operations that require read/write
    // access to the file, like reading or writing.
    fn with_path_fd<F, R>(&self, f: F) -> R
    where
        F: FnOnce(&OwnedFd) -> R,
    {
        let fd = self.file.fd.lock().unwrap();
        f(&fd)
    }

    fn new_child_access_handle(&self, file: Arc<FileData>) -> Arc<Self> {
        Arc::new(Self {
            file: file,
            ino: self.inode_mapping.new_ino(),
            view: self.view.clone(),
            global_ctx: self.global_ctx.clone(),
            logger: self.logger.clone(),
            inode_mapping: self.inode_mapping.clone(),
            open_files: self.open_files.clone(),
        })
    }

    fn resolve_child_inode(
        &self,
        filename: &str
    ) -> Result<(INodeNo, stat::FileStat), String> {
        let res: Result<_, NixErrno> = self.with_path_fd(|parent_fd| {
            let path_fd = nix::fcntl::openat(
                parent_fd.as_fd(),
                filename,
                OFlag::O_PATH | OFlag::O_CLOEXEC,
                Mode::empty()
            )?;

            let stat = nix::sys::stat::fstat(&path_fd)?;

            Ok((path_fd, stat))
        });

        let Ok((path_fd, stat)) = res else {
            self.logger.log_action(
                &self.view,
                Action::Lookup {
                    location: Location { parent: self.file.lower_id.clone(), name: filename.to_string() },
                    result: Err(())
                }
            );
            return Err("Failed to open child path fd".to_string());
        };

        let lower_id = LowerInodeId::from_stat_result(&stat);

        let mut view_access_handles_lock
             = self.view.access_handles.lock().unwrap();

        if let Some(child) = view_access_handles_lock.get(&lower_id) {
            return Ok((child.ino, stat));
        }

        let file = self.global_ctx.get_file_data(
            self.file.lower_id.clone(),
            filename,
            lower_id.clone(),
            path_fd
        );

        let child_access_handle = self.new_child_access_handle(file);

        let ino = child_access_handle.ino;

        self.inode_mapping.insert_access_handle(child_access_handle.clone(), ino);
        view_access_handles_lock.insert(lower_id.clone(), child_access_handle);

        let file_type = stat_to_fuser_kind(&stat);

        self.logger.log_action(
            &self.view,
            Action::Lookup {
                location: Location { parent: self.file.lower_id.clone(), name: filename.to_string() },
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
}

impl FileHandler for PassthroughFile {

    fn lookup_child(
        &self,
        _req: &Request,
        name: &OsStr,
        reply: ReplyEntry
    ) {
        let filename_lossy = name.to_string_lossy();

        let Ok((fuse_ino, stat_result))
            = self.resolve_child_inode(
                &filename_lossy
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

        let maybe_fd = self.open_owned_fd(
            OFlag::O_DIRECTORY, Mode::empty()
        );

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
            let filename = entry.file_name().to_string_lossy();

            if filename == "." || filename == ".." {
                continue;
            }

            let (fuse_ino, stat_result)
                = self.resolve_child_inode(
                    &filename
            ).expect("Failed to resolve child inode.");

            let fuser_kind = stat_to_fuser_kind(&stat_result);

            if reply.add(fuse_ino, offset_of_next_entry as u64,
                         fuser_kind, filename.as_ref()) {
                break;
            }
            offset_of_next_entry += 1;
        }

        self.logger.log_action(&self.view, Action::DirListing { dir: self.file.lower_id.clone() });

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

        let name_as_string = name.to_str().unwrap().to_string();

        let fd = match openat_result {
            Ok(fd) => fd,
            Err(e) => {
                self.logger.log_action(
                    &self.view,
                    Action::Create {
                        location: Location {
                            parent: self.file.lower_id.clone(),
                            name: name_as_string
                        },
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

        let file = self.global_ctx.get_file_data(
            self.file.lower_id.clone(),
            &name_as_string,
            lower_id.clone(),
            path_fd
        );

        let access_handle = self.new_child_access_handle(file);
        let ino = access_handle.ino;

        self.inode_mapping.insert_access_handle(access_handle.clone(), ino);
        let mut access_handles_lock
            = self.view.access_handles.lock().unwrap();
        access_handles_lock.insert(lower_id.clone(), access_handle);

        let open_files = self.open_files.clone();
        let fh = open_files.lock().unwrap().insert(fd);

        self.logger.log_action(
            &self.view,
            Action::Create {
                location: Location {
                    parent: self.file.lower_id.clone(),
                    name: name_as_string
                },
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

        let location_access_handle = Location {
            parent: self.file.lower_id.clone(),
            name: name.to_str().unwrap().to_string()
        };

        match result {
            Ok(()) => {
                self.logger.log_action(
                    &self.view,
                    Action::Unlink {
                        location: location_access_handle,
                        result: Ok(())
                    }
                );
                reply.ok();
            },
            Err(errno) => {
                self.logger.log_action(
                    &self.view,
                    Action::Unlink {
                        location: location_access_handle,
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
        let res
            = self.open_owned_fd(open_flags, Mode::empty());

        let owned_fd = match res {
            Ok(fd) => fd,
            Err(e) => {
                reply.error(Errno::from_i32(e as i32));
                panic!("HANDLE THIS WITH ACTION");
            }
        };

        let open_files = self.open_files.clone();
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
        let open_files = self.open_files.clone();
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

        self.logger.log_action(&self.view, Action::Read { file: self.file.lower_id.clone() });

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
        let open_files = self.open_files.clone();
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

                self.logger.log_action(&self.view, Action::Write { file: self.file.lower_id.clone() });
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
        // O_RDONLY works for files and directories and is sufficient
        // for chmod, chown, and futimens.
        let maybe_fd
            = self.open_owned_fd(
                nix::fcntl::OFlag::O_RDONLY, Mode::empty());

        let fd = match maybe_fd {
            Ok(fd) => fd,
            Err(e) => {
                println!("setattr: Failed to open inode {}: {}", ino.0, e);
                reply.error(Errno::from_i32(e as i32));
                panic!("HANDLE THIS WITH ACTION");
            }
        };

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
            let result = futimens(
                fd.as_fd(),
                &maybe_timeornow_to_timespec(atime),
                &maybe_timeornow_to_timespec(mtime)
            );

            if let Err(e) = result {
                println!("setattr: Failed to futimens inode {}: {}", ino.0, e);
                reply.error(Errno::from_i32(e as i32));
                panic!("HANDLE THIS WITH ACTION");
            }
        }

        // ftruncate
        if let Some(size) = size {
            let maybe_writable_fd
                = self.open_owned_fd(
                    nix::fcntl::OFlag::O_WRONLY, Mode::empty());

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

        self.logger.log_action(
            &self.view,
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

        let open_pathfd_res: Result<_, NixErrno>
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

        let name_as_string = name_to_string(name);

        let (path_fd, stat) = match open_pathfd_res {
            Ok((path_fd, stat)) => (path_fd, stat),
            Err(e) => {
                self.logger.log_action(
                    &self.view,
                    Action::MakeDirectory { 
                        location: Location {
                            parent: self.file.lower_id.clone(),
                            name: name_as_string
                        },
                        result: Err(e as i32),
                    }
                );

                reply.error(Errno::from_i32(e as i32));
                return;
            }
        };

        let lower_id = LowerInodeId::from_stat_result(&stat);

        let file = self.global_ctx.get_file_data(
            self.file.lower_id.clone(),
            &name_as_string,
            lower_id.clone(),
            path_fd
        );

        let access_handle = self.new_child_access_handle(file);
        let ino = access_handle.ino;

        // two ways to access the access_handle, so we insert them into these hashmaps
        self.inode_mapping.insert_access_handle(access_handle.clone(), ino);

        let mut view_access_handles_lock
             = self.view.access_handles.lock().unwrap();
        view_access_handles_lock.insert(lower_id.clone(), access_handle);

        self.logger.log_action(
            &self.view,
            Action::MakeDirectory { 
                location: Location {
                    parent: self.file.lower_id.clone(),
                    name: name_to_string(name)
                },
                result: Ok(lower_id)
            }
        );

        let attr = stat_to_fuser_stat(&ino, &stat);

        reply.entry(&TTL, &attr, fuser::Generation(0));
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
