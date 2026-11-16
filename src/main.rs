mod common;

use std::os::fd::AsFd;
use std::os::fd::AsRawFd;
use std::os::fd::OwnedFd;
use std::sync::Arc;
use std::sync::Mutex;

use std::collections::HashMap;
use std::time::UNIX_EPOCH;

use clap::Parser;
use fuser::FileAttr;
use fuser::FileHandle;
use fuser::FileType;
use fuser::FopenFlags;
use fuser::INodeNo;
use fuser::MountOption;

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

use crate::basic_types::Location;
use crate::common::args::CommonArgs;

use crate::fs::TTL;
use crate::fs::stat_to_fuser_kind;
use crate::fs::stat_to_fuser_stat;
use crate::helper::maybe_timeornow_to_timespec;
use crate::inode_mapping::BackRef;
use crate::open_files::OpenFiles;
use crate::resource_tracker::{ResourceUserAllocater, ResourceUserRef};
use crate::inode_mapping::{PassthroughMapping, MayHaveBackRef, InodeMapping};
use crate::fs::{LowerInodeId, InodeAccessHandle, Logger, HelloFS, ChildBackRef};
use crate::action::{Action, LowerRepr};
use crate::file_handler::FileHandler;
use crate::logger::MyLogger;

use fuser::{Request, ReplyEntry};
use std::ffi::OsStr;
use fuser::Errno;


mod basic_types;
mod resource_tracker;
mod helper;
mod inode_mapping;
mod fs;
mod open_files;
mod action;
mod file_handler;
mod logger;

#[derive(Parser)]
#[command(version, author = "Christopher Berner")]
struct Args {
    #[clap(flatten)]
    common_args: CommonArgs,
}

type ViewId = String;

#[derive(Eq, Hash, PartialEq, Clone)]
struct LowerLookup {
    parent: LowerInodeId,
    name: String
}

const LOWER_PATH: &str = "/tmp/lower";

const HELLO_DIR_ATTR: FileAttr = FileAttr {
    ino: INodeNo::ROOT,
    size: 0,
    blocks: 0,
    atime: UNIX_EPOCH, // 1970-01-01 00:00:00
    mtime: UNIX_EPOCH,
    ctime: UNIX_EPOCH,
    crtime: UNIX_EPOCH,
    kind: FileType::Directory,
    perm: 0o755,
    nlink: 2,
    uid: 501,
    gid: 20,
    rdev: 0,
    flags: 0,
    blksize: 512,
};


type ViewMapper = InodeMapping<MyFsKey, Arc<dyn MyHandler>>;

#[derive(Clone)]
pub struct SimpleInodeAccessHandle {
    fd: Arc<Mutex<OwnedFd>>,
    lower_id: LowerInodeId,
    view: Arc<View>,
    logger: Arc<Mutex<MyLogger>>,
    inode_mapping: Arc<ViewMapper>,
    open_files: Arc<Mutex<OpenFiles>>
}

impl SimpleInodeAccessHandle {
    fn new(
        lower_id: LowerInodeId,
        fd: OwnedFd,
        view: Arc<View>,
        logger: Arc<Mutex<MyLogger>>,
        inode_mapping: Arc<ViewMapper>,
        open_files: Arc<Mutex<OpenFiles>>
    ) -> Self {
        Self {
            fd: Arc::new(Mutex::new(fd)),
            lower_id: lower_id,
            view: view,
            logger: logger,
            inode_mapping: inode_mapping,
            open_files: open_files,
        }
    }
}

impl MayHaveBackRef<MyFsKey> for SimpleInodeAccessHandle {
    fn get_back_ref(&self) -> Option<MyFsKey> {
        Some(MyFsKey {
            lower_id: self.lower_id.clone(),
            view_id: self.view.id.clone()
        })
    }
}

impl LowerRepr for SimpleInodeAccessHandle {
    fn lower_repr(&self) -> String {
        format!("{}", self.lower_id)
    }
}

impl InodeAccessHandle for SimpleInodeAccessHandle {
    type BackRefType = MyFsKey;

    fn fd_access(&self) -> Arc<Mutex<OwnedFd>> {
        self.fd.clone()
    }

    fn open_child_access_handle(&self, lower_id: LowerInodeId, filename: &str) -> Result<Self, i32> {
        let maybe_fd = self.with_path_fd(|parent_fd| {
            nix::fcntl::openat(
                parent_fd.as_fd(),
                filename,
                OFlag::O_PATH | OFlag::O_CLOEXEC,
                Mode::empty()
            )
        });

        let Ok(fd) = maybe_fd else {
            return Err(maybe_fd.unwrap_err() as i32);
        };

        Ok(Self {
            fd: Arc::new(Mutex::new(fd)),
            lower_id: lower_id,
            view: self.view.clone(),
            logger: self.logger.clone(),
            inode_mapping: self.inode_mapping.clone(),
            open_files: self.open_files.clone(),
        })
    }
}

impl GetView for SimpleInodeAccessHandle {
    fn get_view(&self) -> Arc<View> {
        self.view.clone()
    }
}

impl SimpleInodeAccessHandle {
    fn resolve_child_inode(
        &self,
        filename: &str
    ) -> Result<(INodeNo, stat::FileStat), String> {
        let maybe_stat_result = self.fstat_child(filename);

        let stat_result = match maybe_stat_result {
            Ok(stat) => stat,
            Err(_) => return Err("Lower inode stat failed".to_string()),
        };

        let lower_id = LowerInodeId::from_stat_result(&stat_result);

        let key = self.child_back_ref(lower_id.clone());

        if let Some(ino) = self.inode_mapping.back_ref(&key) {
            return Ok((ino, stat_result));
        }

        let child_access_handle = match self.open_child_access_handle(lower_id, filename) {
            Ok(child_access_handle) => child_access_handle,
            Err(e) => {
                self.logger.log_action(
                    Action::Lookup {
                        location: Location { parent: self.clone(), name: filename.to_string() },
                        result: Err(())
                    }
                );
                return Err(format!("Failed to open child access handle: {}", e));
            }
        };

        let child_access_handle_arc = Arc::new(child_access_handle.clone());

        let ino = self.inode_mapping.new_ino();
        self.inode_mapping.insert_access_handle(child_access_handle_arc, ino);

        self.logger.log_action(
            Action::Lookup {
                location: Location { parent: self.clone(), name: filename.to_string() },
                result: Ok(child_access_handle)
            }
        );

        Ok((ino, stat_result))
    }

    fn get_attr_handler(&self) -> SimpleInodeAccessHandleGetAttr {
        SimpleInodeAccessHandleGetAttr {
            fd: self.fd.clone(),
        }
    }
}

trait MyHandler: FileHandler + MayHaveBackRef<MyFsKey> {}

impl<T> MyHandler for T
where
    T: FileHandler + MayHaveBackRef<MyFsKey>,
{}

impl FileHandler for SimpleInodeAccessHandle {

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

        self.logger.log_action(Action::DirListing { dir: self.clone() });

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
                oflag | OFlag::O_CREAT | OFlag::O_CLOEXEC,
                mode
            )
        });

        let name_as_string = name.to_str().unwrap().to_string();

        let fd = match openat_result {
            Ok(fd) => fd,
            Err(e) => {
                self.logger.log_action(Action::Create {
                    location: Location {
                        parent: self.clone(),
                        name: name_as_string
                    },
                    result: Err(e as i32)
                });
                reply.error(Errno::from_i32(e as i32));
                return;
            }
        };

        let maybe_stat_result = self.fstat_child(&name_as_string);

        let stat_result = match maybe_stat_result {
            Ok(stat) => stat,
            Err(err) => {
                println!("create: Failed to stat child: {}", err);
                reply.error(Errno::from_i32(err as i32));
                return;
            },
        };

        let lower_id = LowerInodeId::from_stat_result(&stat_result);

        let access_handle
            = match self.open_child_access_handle(lower_id.clone(), &name_as_string) {
            Ok(res) => res,
            Err(e) => {
                println!("create: Failed to resolve just created child: {}", e);
                reply.error(Errno::from_i32(e as i32));
                return;
            }
        };

        let access_handle_arc = Arc::new(access_handle.clone());

        let ino = self.inode_mapping.new_ino();
        self.inode_mapping.insert_access_handle(access_handle_arc, ino);

        let open_files = self.open_files.clone();
        let fh = open_files.lock().unwrap().insert(fd);

        self.logger.log_action(
            Action::Create {
                location: Location {
                    parent: self.clone(),
                    name: name_as_string
                },
                result: Ok(access_handle)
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
            parent: self.clone(),
            name: name.to_str().unwrap().to_string()
        };

        match result {
            Ok(()) => {
                self.logger.log_action(
                    Action::Unlink {
                        location: location_access_handle,
                        result: Ok(())
                    }
                );
                reply.ok();
            },
            Err(errno) => {
                self.logger.log_action(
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

        self.logger.log_action(Action::Read { file: self.clone() });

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

                self.logger.log_action(Action::Write { file: self.clone() });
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
            Action::SetAttributes { file: self.clone() }
        );

        let fuser_stat = stat_to_fuser_stat(&ino, &stat_result);
        reply.attr(&TTL, &fuser_stat);
    }
}

struct SimpleInodeAccessHandleGetAttr {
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

trait GetAttr: Send + Sync {
    fn get_attr(&self, ino: INodeNo) -> Result<FileAttr, Errno>;
}

struct DirEntry {
    ino: INodeNo,
    handler: Box<dyn GetAttr>,
}

struct StaticDir {
    attr: FileAttr,
    entries: HashMap<String, DirEntry>
}

impl StaticDir {
    fn new(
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

struct View {
    id: ViewId,

    actions: boxcar::Vec<Arc<Action<SimpleInodeAccessHandle>>>,
    resource_user: ResourceUserRef,
}

impl View {
    fn consume_action(&self, action: Action<SimpleInodeAccessHandle>) {
        println!("View {} -> Action: {}", self.id, action);

        self.actions.push(Arc::new(action));
    }
}

trait GetView {
    fn get_view(&self) -> Arc<View>;
}

impl<AH: LowerRepr + GetView> GetView for Action<AH> {
    fn get_view(&self) -> Arc<View> {
        let action_handle = match self {
            Action::Lookup { location, .. } => &location.parent,
            Action::Create { location, .. } => &location.parent,
            Action::Unlink { location, .. } => &location.parent,
            Action::Read { file } => file,
            Action::Write { file } => file,
            Action::DirListing { dir } => dir,
            Action::SetAttributes { file } => file,
            Action::Rename { file, .. } => file,
            Action::Move { file, .. } => file, // or new_parent depending on the intended semantics
        };

        action_handle.get_view()
    }
}

#[derive(Hash, Eq, PartialEq, Clone, Debug)]
pub struct MyFsKey {
    lower_id: LowerInodeId,
    view_id: ViewId,
}

impl ChildBackRef<MyFsKey> for SimpleInodeAccessHandle {
    fn child_back_ref(&self, lower_id: LowerInodeId) -> MyFsKey {
        MyFsKey {
            lower_id,
            view_id: self.view.id.clone(),
        }
    }
}

impl std::fmt::Display for MyFsKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "MyFsKey {{ lower_id: {:?}, view_id: {} }}", self.lower_id, self.view_id)
    }
}

fn main() {
    let args = Args::parse();
    env_logger::init();

    let mut cfg = args.common_args.config();
    cfg.mount_options
        .extend([MountOption::RW, MountOption::FSName("hello".to_string())]);

    cfg.acl = fuser::SessionACL::All;

    let mut resource_user_allocater = ResourceUserAllocater::new();

    let inode_mapping: InodeMapping<MyFsKey, Arc<dyn MyHandler>> = InodeMapping::new();

    let am_mapping = Arc::new(inode_mapping);

    let logger = MyLogger::new();

    let am_logger = Arc::new(Mutex::new(logger));

    let open_files = Arc::new(Mutex::new(OpenFiles::new()));

    let mut root_entries = HashMap::<String, DirEntry>::new();

    let names = vec!["test", "test2"];

    for id in names {
        // Open dir fd
        let lower_path = std::path::Path::new(LOWER_PATH);
        let lower_fd = nix::fcntl::open(
            lower_path,
            OFlag::O_PATH | OFlag::O_CLOEXEC,
            Mode::empty()
        ).unwrap();
        let stat = nix::sys::stat::fstat(&lower_fd)
            .expect(&format!("Could not stat lower path {}", LOWER_PATH));
        let lower_id = LowerInodeId::from_stat_result(&stat);

        // Inode mapping for the root directory of the lower filesystem
        let main_ino = am_mapping.new_ino();

        let test_view = Arc::new(
            View {
                id: id.to_string(),
                actions: boxcar::Vec::new(),
                resource_user: resource_user_allocater.allocate()
            }
        );

        let access_handle = SimpleInodeAccessHandle::new(
            lower_id,
            lower_fd,
            test_view.clone(),
            am_logger.clone(),
            am_mapping.clone(),
            open_files.clone(),
        );

        root_entries.insert(id.to_string(), DirEntry {
            ino: main_ino,
            handler: Box::new(access_handle.get_attr_handler()),
        });

        let arc_access_handle = Arc::new(access_handle);

        am_mapping.insert_access_handle(arc_access_handle, main_ino);
    }

    am_mapping.insert_access_handle(StaticDir::new(
        INodeNo::ROOT,
        HELLO_DIR_ATTR,
        root_entries,
        Box::new(HELLO_DIR_ATTR),
    ), INodeNo::ROOT);

    let fs = HelloFS::new(
        args.common_args.n_threads,
        am_mapping,
        args.common_args.allow_foreign_access,
        open_files,
    );

    fuser::mount(fs, &args.common_args.mount_point, &cfg).unwrap();
}