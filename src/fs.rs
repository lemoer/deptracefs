
use std::os::fd::AsFd;
use std::os::fd::AsRawFd;
use std::os::fd::OwnedFd;
use std::sync::Arc;
use std::sync::Mutex;

use std::cell::Cell;
use std::collections::HashMap;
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
use fuser::ReplyAttr;
use fuser::ReplyData;
use fuser::ReplyDirectory;
use fuser::ReplyEmpty;
use fuser::ReplyEntry;
use fuser::Request;

use fuser::WriteFlags;
use nix::fcntl::AtFlags;
use nix::libc;
use nix::libc::mode_t;
use nix::sys::stat;
use nix::dir::Dir;
use nix::fcntl::OFlag;
use nix::sys::stat::Mode;
use nix::sys::stat::futimens;
use nix::unistd::Gid;
use nix::unistd::Uid;
use nix::unistd::fchownat;
use nix::unistd::ftruncate;

use crate::basic_types::{LocationAccessHandle, to_location_access};
use crate::inode_mapping::{PassthroughMapping, GetKey};
use crate::open_files::OpenFiles;
use crate::helper::maybe_timeornow_to_timespec;
use crate::action::{Action, LowerRepr};
use crate::{ViewId, View}; // TODO: get rid of...

thread_local! {
    static THREAD_INDEX: Cell<Option<usize>> = const { Cell::new(None) };
}

const TTL: Duration = Duration::ZERO; // 1 second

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

pub trait ChildKey {
    fn child_key(&self, lower_id: LowerInodeId) -> Self;
}

pub trait Logger {
    type InodeAccessHandleType: InodeAccessHandle + LowerRepr;

    fn log_action(&self, action: Action<Self::InodeAccessHandleType>);
}

pub trait ToBeDeprecated {
    fn to_be_deprecated(&self) -> HashMap<ViewId, Arc<View>>;
}

fn stat_to_fuser_kind(stat: &stat::FileStat) -> FileType {
    match stat.st_mode & 0o170000 {
        0o040000 => FileType::Directory,
        0o100000 => FileType::RegularFile,
        0o120000 => FileType::Symlink,
        _ => FileType::RegularFile, // Default to regular file for other types
    }
}

fn stat_to_fuser_stat(fuse_ino: &INodeNo, stat: &stat::FileStat) -> FileAttr {
    FileAttr {
        ino: fuse_ino.clone(),
        size: stat.st_size as u64,
        blocks: stat.st_blocks as u64,
        atime: UNIX_EPOCH + Duration::from_secs(stat.st_atime as u64),
        mtime: UNIX_EPOCH + Duration::from_secs(stat.st_mtime as u64),
        ctime: UNIX_EPOCH + Duration::from_secs(stat.st_ctime as u64),
        crtime: UNIX_EPOCH, // Not available in nix::sys::stat::FileStat
        kind: stat_to_fuser_kind(stat),
        perm: (stat.st_mode & 0o7777) as u16,
        nlink: stat.st_nlink as u32,
        uid: stat.st_uid,
        gid: stat.st_gid,
        rdev: stat.st_rdev as u32,
        flags: 0, // Not available in nix::sys::stat::FileStat
        blksize: stat.st_blksize as u32,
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

pub trait InodeAccessHandle: Sized {
    type KeyType;

    fn fd_access(&self) -> Arc<Mutex<OwnedFd>>;

    fn open_owned_fd(
        &self,
        oflag: OFlag,
        mode: Mode
    ) -> nix::Result<OwnedFd>
    {
        let fd_access = self.fd_access();
        let fd = fd_access.lock().unwrap();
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
        let fd_access = self.fd_access();
        let fd = fd_access.lock().unwrap();
        f(&fd)
    }

    fn fstat_child(&self, filename: &str) -> nix::Result<libc::stat> {
        self.with_path_fd(|parent_fd| {
            nix::sys::stat::fstatat(
                parent_fd.as_fd(),
                filename,
                nix::fcntl::AtFlags::empty()
            )
        })
    }

    fn open_child_access_handle(&self, lower_id: LowerInodeId, filename: &str) -> Result<Self, i32> ;
}


pub struct HelloFS<T: PassthroughMapping, L: Logger> {
    reads_per_thread: Vec<AtomicU64>,
    next_thread_index: AtomicUsize,

    inode_mapping: T,
    logger: L,

    open_files: OpenFiles,

    allow_foreign_access: bool,
    fuse_uid: nix::unistd::Uid,
    fuse_gid: nix::unistd::Gid,
}

impl<
    T: PassthroughMapping<InodeAccessHandleType = AH, KeyType = K>
        + ToBeDeprecated,
    L: Logger<InodeAccessHandleType = AH>,
    AH,
    K
> HelloFS<T, L>
where
    AH: Clone + GetKey<KeyType = K> + InodeAccessHandle<KeyType = K> + LowerRepr,
    K: LowerRepr + ChildKey,
{
    pub fn new(n_threads: usize, inode_mapping: T, allow_foreign_access: bool, logger: L) -> Self {
        HelloFS {
            reads_per_thread: (0..n_threads)
                .map(|_| AtomicU64::new(0))
                .collect(),
            next_thread_index: AtomicUsize::new(0),

            inode_mapping: inode_mapping,
            logger: logger,

            open_files: OpenFiles::new(),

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

    fn resolve_child_inode(
        &self,
        parent_handle: AH,
        filename: &str
    ) -> Result<(INodeNo, stat::FileStat), String> {
        let maybe_stat_result = parent_handle.fstat_child(filename);

        let stat_result = match maybe_stat_result {
            Ok(stat) => stat,
            Err(_) => return Err("Lower inode stat failed".to_string()),
        };

        let lower_id = LowerInodeId::from_stat_result(&stat_result);

        let key = parent_handle.get_key().child_key(lower_id.clone());

        if let Some(ino) = self.inode_mapping.get_ino(&key) {
            return Ok((ino, stat_result));
        }

        let child_access_handle = match parent_handle.open_child_access_handle(lower_id, filename) {
            Ok(child_access_handle) => child_access_handle,
            Err(e) => {
                self.logger.log_action(
                    Action::Lookup {
                        location: to_location_access(parent_handle, filename.to_string()),
                        result: Err(())
                    }
                );
                return Err(format!("Failed to open child access handle: {}", e));
            }
        };

        let ino = self.inode_mapping.new_ino();
        self.inode_mapping.insert_access_handle(&child_access_handle, ino);

        self.logger.log_action(
            Action::Lookup {
                location: to_location_access(parent_handle, filename.to_string()),
                result: Ok(child_access_handle)
            }
        );

        Ok((ino, stat_result))
    }

    fn readdir_view(
        &self,
        access_handle: AH,
        req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        self.assert_same_rights(req, ino);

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

        let maybe_fd = access_handle.open_owned_fd(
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
                    access_handle.clone(),
                    &filename
            ).expect("Failed to resolve child inode.");

            let fuser_kind = stat_to_fuser_kind(&stat_result);

            if reply.add(fuse_ino, offset_of_next_entry as u64,
                         fuser_kind, filename.as_ref()) {
                break;
            }
            offset_of_next_entry += 1;
        }

        self.logger.log_action(Action::DirListing { dir: access_handle });

        reply.ok();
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
}

impl<
    T: PassthroughMapping<InodeAccessHandleType = AH, KeyType = K>
        + ToBeDeprecated,
    L: Logger<InodeAccessHandleType = AH> + Send + Sync + 'static,
    AH,
    K,
> Filesystem for HelloFS<T, L>
where
    AH: Clone + GetKey<KeyType = K> + InodeAccessHandle<KeyType = K> + LowerRepr,
    K: LowerRepr + ChildKey,
{
    fn lookup(&self, req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        self.assert_same_rights(req, parent);

        match self.inode_mapping.get_access_handle(&parent) {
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

                if u64::from(parent) == 1 {
                    let cloned_views = self.inode_mapping.to_be_deprecated();
                    for (view_name, view) in &cloned_views {
                        if view_name != name.to_str().unwrap() {
                            continue;
                        }

                        let access_handle = 
                            self.inode_mapping.get_access_handle(&view.main_ino).expect(
                            "Main dir inode should always have file info."
                        );

                        let stat_result
                            = access_handle.with_path_fd(|fd| {
                            nix::sys::stat::fstat(fd)
                        });

                        let Ok(stat) = stat_result else {
                            reply.error(Errno::ENOENT);
                            return;
                        };

                        let fuser_stat = stat_to_fuser_stat(&view.main_ino, &stat);

                        reply.entry(&TTL, &fuser_stat, fuser::Generation(0));
                        return;
                    }
                }

                reply.error(Errno::ENOENT);
                return;
            }
            Some(parent_handle) => {
                let filename_lossy = name.to_string_lossy();

                let Ok((fuse_ino, stat_result)) 
                    = self.resolve_child_inode(
                        parent_handle,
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
            = self.inode_mapping.get_access_handle(&parent)
        else {
            println!("create: Inode {} is not inside a view.", parent.0);
            reply.error(Errno::EPERM);
            return;
        };

        let oflag = OFlag::from_bits_truncate(flags);
        let mode = Mode::from_bits_truncate(mode & !umask);

        let openat_result
            = parent_handle.with_path_fd(|parent_fd| {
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
                    location: LocationAccessHandle {
                        parent_access_handle: parent_handle,
                        name: name_as_string
                    },
                    result: Err(e as i32)
                });
                reply.error(Errno::from_i32(e as i32));
                return;
            }
        };

        let maybe_stat_result = parent_handle.fstat_child(&name_as_string);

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
            = match parent_handle.open_child_access_handle(lower_id.clone(), &name_as_string) {
            Ok(res) => res,
            Err(e) => {
                println!("create: Failed to resolve just created child: {}", e);
                reply.error(Errno::from_i32(e as i32));
                return;
            }
        };

        let ino = self.inode_mapping.new_ino();
        self.inode_mapping.insert_access_handle(&access_handle, ino);

        let fh = self.open_files.insert(fd);

        self.logger.log_action(
            Action::Create {
                location: LocationAccessHandle {
                    parent_access_handle: parent_handle,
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

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        match u64::from(ino) {
            1 => reply.attr(&TTL, &HELLO_DIR_ATTR),
            2 => reply.attr(&TTL, &HELLO_TXT_ATTR),
            3 => {
                let content = self.stats_content();
                let mut attr = STATS_PER_THREAD_ATTR;
                attr.size = content.len() as u64;
                // Must use zero TTL, otherwise previous size is cached.
                reply.attr(&Duration::ZERO, &attr);
            },
            _ => {
                let Some(access_handle) = self.inode_mapping.get_access_handle(&ino) else {
                    println!("Inode {} not found in mapping.", ino.0);
                    reply.error(Errno::ENOENT);
                    return;
                };


                let res 
                    = access_handle.with_path_fd(|fd| {
                    nix::sys::stat::fstat(fd)
                });

                let Ok(stat) = res else {
                    println!("Failed to stat inode: {}", ino.0);
                    reply.error(Errno::ENOENT);
                    return;
                };

                let fuser_stat = stat_to_fuser_stat(&ino, &stat);
                reply.attr(&TTL, &fuser_stat);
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
        _ctime: Option<std::time::SystemTime>,
        _fh: Option<FileHandle>,
        _crtime: Option<std::time::SystemTime>, // only used in macos
        _chgtime: Option<std::time::SystemTime>, // only used in macos
        _bkuptime: Option<std::time::SystemTime>, // only used in macos
        _flags: Option<fuser::BsdFileFlags>, // only used in macos
        reply: ReplyAttr,
    )
    {
        self.assert_same_rights(req, ino);

        let Some(access_handle) = self.inode_mapping.get_access_handle(&ino) else {
            println!("setattr: Inode {} is not inside a view.", ino.0);
            reply.error(Errno::EPERM);
            return;
        };

        // O_RDONLY works for files and directories and is sufficient 
        // for chmod, chown, and futimens.
        let maybe_fd
            = access_handle.open_owned_fd(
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
                = access_handle.open_owned_fd(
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
            Action::SetAttributes { file: access_handle }
        );

        let fuser_stat = stat_to_fuser_stat(&ino, &stat_result);
        reply.attr(&TTL, &fuser_stat);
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
            = self.inode_mapping.get_access_handle(&ino)
        else {
            println!("open: Inode {} is not inside a view.", ino.0);
            reply.opened(FileHandle(0), FopenFlags::FOPEN_DIRECT_IO);
            return;
        };

        let open_flags = OFlag::from_bits_truncate(flags.0);
        let res
            = access_handle.open_owned_fd(open_flags, Mode::empty());

        let owned_fd = match res {
            Ok(fd) => fd,
            Err(e) => {
                println!("open: Failed to open inode {}: {}", ino.0, e);
                reply.error(Errno::from_i32(e as i32));
                panic!("HANDLE THIS WITH ACTION");
            }
        };

        let file_handle = self.open_files.insert(owned_fd);

        reply.opened(file_handle, FopenFlags::FOPEN_DIRECT_IO);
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
        self.open_files.release(fh);
        reply.ok();
    }

    fn read(
        &self,
        req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyData,
    ) {
        self.assert_same_rights(req, ino);

        match self.inode_mapping.get_access_handle(&ino) {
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
                let maybe_fd = self.open_files.get(fh);

                let Some(fd) = maybe_fd else {
                    println!("read: File handle {} not found in open files.", fh.0);
                    reply.error(Errno::EBADF);
                    return;
                };

                // read the data into a buffer and return it
                let mut buf = vec![0u8; size as usize];
                let res = nix::sys::uio::pread(
                    fd.as_fd(), &mut buf, offset as i64);

                self.logger.log_action(Action::Read { file: access_handle });

                match res {
                    Ok(n) => {
                        reply.data(&buf[..n]);
                    }
                    Err(e) => {
                        println!("read: Failed to pread: {}", e);
                        reply.error(Errno::from_i32(-(e as i32)));
                    }
                }
            },
        }
    }

    fn write(
        &self,
        req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        data: &[u8],
        _write_flags: WriteFlags,
        _open_flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: fuser::ReplyWrite,
    ) {
        self.assert_same_rights(req, _ino);

        let Some(access_handle) = self.inode_mapping.get_access_handle(&_ino) else {
            // Static files are read-only, so we don't allow writes to them
            reply.error(Errno::EPERM);
            return;
        };

        let maybe_fd = self.open_files.get(fh);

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

                self.logger.log_action(Action::Write { file: access_handle });
            }
            Err(e) => {
                println!("write: Failed to pwrite: {}", e);
                reply.error(Errno::from_i32(e as i32));
            }
        }
    }

    fn readdir(
        &self,
        req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        if let Some(access_handle) = self.inode_mapping.get_access_handle(&ino){
            return self.readdir_view(access_handle, req, ino, _fh, offset, reply);
        }

        let mut entries = vec![
            (1, FileType::Directory, "."),
            (1, FileType::Directory, ".."),
            (2, FileType::RegularFile, "hello.txt"),
            (3, FileType::RegularFile, "stats-per-thread"),
        ];

        let cloned_views = self.inode_mapping.to_be_deprecated();
        for entry in &cloned_views {
            entries.push((entry.1.main_ino.0, FileType::Directory, entry.0.as_str()));
        }

        for (i, entry) in entries.into_iter().enumerate().skip(offset as usize) {
            // i + 1 means the index of the next entry
            if reply.add(INodeNo(entry.0), (i + 1) as u64, entry.1, entry.2) {
                break;
            }
        }
        reply.ok();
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
            self.inode_mapping.get_access_handle(&parent)
        else {
            // outside of views, we do not support unlink.
            reply.error(Errno::ENOTSUP);
            return;
        };

        let result = parent_access_handle.with_path_fd(|dirfd| {
            nix::unistd::unlinkat(
                dirfd,
                name,
                nix::unistd::UnlinkatFlags::NoRemoveDir
            )
        });

        let location_access_handle = LocationAccessHandle {
            parent_access_handle,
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
}
