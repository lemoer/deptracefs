mod common;

use std::fmt;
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

use clap::Parser;
use fuser::Errno;
use fuser::FileAttr;
use fuser::FileHandle;
use fuser::FileType;
use fuser::Filesystem;
use fuser::FopenFlags;
use fuser::INodeNo;
use fuser::LockOwner;
use fuser::MountOption;
use fuser::OpenFlags;
use fuser::ReplyAttr;
use fuser::ReplyData;
use fuser::ReplyDirectory;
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

use crate::INodeScope::InsideView;
use crate::ViewRef::NoView;
use crate::ViewRef::ViewName;
use crate::common::args::CommonArgs;
use crate::resource_tracker::MarkResult;
use crate::resource_tracker::Resource;
use crate::resource_tracker::ResourceTracker;
use crate::resource_tracker::ResourceUserRegistration;

mod resource_tracker;
mod helper;

thread_local! {
    static THREAD_INDEX: Cell<Option<usize>> = const { Cell::new(None) };
}

#[derive(Parser)]
#[command(version, author = "Christopher Berner")]
struct Args {
    #[clap(flatten)]
    common_args: CommonArgs,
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

#[derive(Eq, Hash, PartialEq, Clone)]
enum ViewRef {
    NoView,
    ViewName(String)
}

#[derive(Eq, Hash, PartialEq, Clone, Debug)]
struct LowerId {
    dev: u64,
    ino: u64
}

impl Resource for LowerId {}

#[derive(Eq, Hash, PartialEq, Clone)]
struct LowerLookup {
    parent: LowerId,
    name: String
}

impl Resource for LowerLookup {}

#[derive(Eq, Hash, PartialEq, Clone)]
struct LowerRef {
    dev: u64,
    ino: u64,
    view_ref: ViewRef,
}

impl LowerRef {
    fn from_stat_result(stat: &stat::FileStat, view_ref: ViewRef) -> Self {
        LowerRef {
            dev: stat.st_dev,
            ino: stat.st_ino,
            view_ref: view_ref,
        }
    }

    fn lower_id(&self) -> LowerId {
        LowerId { dev: self.dev, ino: self.ino }
    }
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

const LOWER_PATH: &str = "/tmp/lower";
const MAX_STATIC_FUSE_ENTRIES: u64 = 1000;

struct InodeMappingData {
    lower_to_fuse: HashMap<LowerRef, INodeNo>,
    fuse_to_lower: HashMap<INodeNo, LowerRef>,
    fuse_to_lower_fd: HashMap<INodeNo, OwnedFd>,
    next_fuse_ino: u64,
}

struct InodeMapping(Mutex<InodeMappingData>);

impl InodeMapping {
    fn get_lower_id(&self, fuse_ino: &INodeNo) -> Option<LowerId> {
        let mapping = self.0.lock().unwrap();
        let lookup_res = mapping.fuse_to_lower.get(fuse_ino);

        lookup_res.map(|lower| lower.lower_id())
    }

    fn get_view_ref(&self, fuse_ino: &INodeNo) -> ViewRef {
        let mapping = self.0.lock().unwrap();
        let lookup_res = mapping.fuse_to_lower.get(fuse_ino);

        match lookup_res {
            None => NoView,
            Some(lower_id) => lower_id.view_ref.clone() 
        }
    }

    fn lower_to_fuse(&self, lower_id: &LowerRef) -> Option<INodeNo> {
        let mapping = self.0.lock().unwrap();
        return mapping.lower_to_fuse.get(lower_id).cloned();
    }

    fn insert_from_parent_fuse_ino_and_filename(&self, lower_id: LowerRef, parent_fuse_ino: INodeNo, filename: &str) -> Result<INodeNo, nix::errno::Errno> {
        let maybe_fd = self.maybe_with_path_fd(parent_fuse_ino, |parent_fd| {
            nix::fcntl::openat(
                parent_fd.as_fd(),
                filename,
                OFlag::O_PATH | OFlag::O_CLOEXEC,
                Mode::empty()
            )
        });

        let Some(fd) = maybe_fd else {
            return Err(nix::errno::Errno::ENOENT);
        };

        let Ok(fd) = fd else {
            return Err(fd.unwrap_err());
        };

        Ok(self.insert_path_fd(lower_id, fd))
    }

    fn insert_path_fd(
        &self,
        lower_id: LowerRef,
        fd: OwnedFd
    ) -> INodeNo {
        let mut mapping = self.0.lock().unwrap();

        let new_fuse_ino = INodeNo(mapping.next_fuse_ino);
        mapping.next_fuse_ino += 1;
        mapping.lower_to_fuse.insert(lower_id.clone(), new_fuse_ino);
        mapping.fuse_to_lower.insert(new_fuse_ino, lower_id.clone());
        mapping.fuse_to_lower_fd.insert(new_fuse_ino, fd);
        new_fuse_ino
    }

    fn maybe_open_owned_fd(&self, fuse_ino: INodeNo, oflag: OFlag, mode: Mode) -> Option<nix::Result<OwnedFd>> {
        let mapping = self.0.lock().unwrap();
        let fd = mapping.fuse_to_lower_fd.get(&fuse_ino)?;
        let path = format!("/proc/self/fd/{}", fd.as_raw_fd());

        let result = nix::fcntl::open(
            path.as_str(),
            oflag | OFlag::O_CLOEXEC,
            mode,
        );
        Some(result)
    }

    // maybe_with_path_fd() allows to perform short operations on the path fd
    // without cloning the fd. This is useful for operations like fstat,
    // where we don't need to keep the fd open after the operation.
    // It should be be used rarely, because it holds a lock on the mapping
    // for the duration of the operation, which can block other threads from
    // accessing the mapping. Furthermore, it is noted that the fd only has
    // O_PATH, so it cannot be used for operations that require read/write
    // access to the file, like reading or writing.
    fn maybe_with_path_fd<F, R>(&self, fuse_ino: INodeNo, f: F) -> Option<R>
    where
        F: FnOnce(&OwnedFd) -> R,
    {
        let mapping = self.0.lock().unwrap();
        let lower_fd = mapping.fuse_to_lower_fd.get(&fuse_ino)?;
        Some(f(lower_fd))
    }
}

struct OpenFiles {
    open_fds: Mutex<HashMap<FileHandle, Arc<OwnedFd>>>,
    current_fh: AtomicU64,
}

impl OpenFiles {
    fn insert(&self, fd: OwnedFd) -> FileHandle {
        let fh = self.current_fh.fetch_add(1, Ordering::SeqCst);
        let file_handle = FileHandle(fh);
        let mut open_fds = self.open_fds.lock().unwrap();
        if open_fds.contains_key(&file_handle) {
            panic!("File handle collision: {}", fh);
        }
        open_fds.insert(file_handle, Arc::new(fd));
        file_handle
    }

    fn get(&self, file_handle: FileHandle) -> Option<Arc<OwnedFd>> {
        let open_fds = self.open_fds.lock().unwrap();
        open_fds.get(&file_handle).cloned()
    }

    fn release(&self, file_handle: FileHandle) {
        let mut open_fds = self.open_fds.lock().unwrap();
        open_fds.remove(&file_handle);
        // The fd is closed when the OwnedFd is dropped, which happens when it is removed
        // from the HashMap (which we just did) and there AND there are no
        // other references to it due to the Arc<OwnedFd>.
    }
}

struct View {
    main_ino: INodeNo,
    name: String,

    actions: boxcar::Vec<Arc<Action>>,
    ino_tracker_registration: Arc<ResourceUserRegistration<LowerId>>,
    lookup_tracker_registration: Arc<ResourceUserRegistration<LowerLookup>>,
}

impl View {
    fn consume_action(&self, action: Action) {
        println!("View {} -> Action: {}", self.name, action);

        self.actions.push(Arc::new(action));
    }

    fn get_view_ref(&self) -> ViewRef {
        ViewRef::ViewName(self.name.clone())
    }
}

enum Action {
    FailedLookup { parent: INodeNo, name: String },
    InitialUse { file: INodeNo, initial_parent: INodeNo,
                 initial_filename: String},
    Read { file: INodeNo },
    Write { file: INodeNo },
    DirListing { dir: INodeNo },
    Create { file: INodeNo, parent: INodeNo, name: String },
    CreateFailed { parent: INodeNo, name: String },
    Rename { file: INodeNo, new_name: String },
    Move { file: INodeNo, new_parent: INodeNo },
}

impl fmt::Display for Action {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Action::FailedLookup { parent, name } => {
                write!(f, "FailedLookup {{ parent: {}, name: {} }}", parent.0, name)
            }
            Action::InitialUse { file, initial_parent, initial_filename } => {
                write!(f, "InitialUse {{ file: {}, initial_parent: {}, initial_filename: {} }}", file.0, initial_parent.0, initial_filename)
            }
            Action::Read { file } => {
                write!(f, "Read {{ file: {} }}", file.0)
            }
            Action::Write { file } => {
                write!(f, "Write {{ file: {} }}", file.0)
            }
            Action::Rename { file, new_name } => {
                write!(f, "Rename {{ file: {}, new_name: {} }}", file.0, new_name)
            }
            Action::Create { file, parent, name } => {
                write!(f, "Create {{ file: {}, parent: {}, name: {} }}", file.0, parent.0, name)
            }
            Action::CreateFailed { parent, name } => {
                write!(f, "CreateFailed {{ parent: {}, name: {} }}", parent.0, name)
            }
            Action::Move { file, new_parent } => {
                write!(f, "Move {{ file: {}, new_parent: {} }}", file.0, new_parent.0)
            }
            Action::DirListing { dir } => {
                write!(f, "DirListing {{ dir: {} }}", dir.0)
            }
        }
    }
}

struct HelloFS {
    reads_per_thread: Vec<AtomicU64>,
    next_thread_index: AtomicUsize,

    inode_mapping: InodeMapping,
    views: HashMap<String, Arc<View>>,

    open_files: OpenFiles,

    ino_tracker: ResourceTracker<LowerId>,
    lookup_tracker: ResourceTracker<LowerLookup>,
}

enum INodeScope {
    NoScope,
    InsideView(Arc<View>),
}

impl HelloFS {
    fn inode_scope(&self, ino: INodeNo) -> INodeScope {
        let view_ref = self.inode_mapping.get_view_ref(&ino);
        if matches!(view_ref, NoView) {
            return INodeScope::NoScope;
        }

        match self.resolve_view_ref(&view_ref) {
            Ok(view) => INodeScope::InsideView(view),
            Err(err) => panic!("Bug: {}", err),
        }
    }

    fn resolve_lower_id_or_panic(&self, ino: INodeNo) -> LowerId {
        let maybe_lower_id
            = self.inode_mapping.get_lower_id(&ino);

        match maybe_lower_id {
            Some(lower_id) => lower_id,
            None => {
                panic!("Bug: lower id could not be resolved.")
            }
        }
    }

    fn new_action(&self, view: &View, action: Action) {
        let mark_result = match action {
            Action::Read { file: ino }
            | Action::DirListing { dir: ino } => {
                let lower_id = self.resolve_lower_id_or_panic(ino);

                self.ino_tracker.mark_access(
                    view.ino_tracker_registration.clone(),
                    Arc::new(lower_id)
                )
            }
            Action::Write { file: ino } => {
                let lower_id = self.resolve_lower_id_or_panic(ino);

                self.ino_tracker.mark_modification(
                    view.ino_tracker_registration.clone(),
                    Arc::new(lower_id)
                )
            }
            Action::InitialUse {
                initial_parent: parent_ino,
                initial_filename: ref filename,
                ..
            } | Action::FailedLookup {
                parent: parent_ino,
                name: ref filename
            } => {
                let parent_lower_id = self.resolve_lower_id_or_panic(parent_ino);
                let lower_lookup = LowerLookup {
                    parent: parent_lower_id,
                    name: filename.clone(),
                };

                self.lookup_tracker.mark_access(
                    view.lookup_tracker_registration.clone(),
                    Arc::new(lower_lookup)
                )
            }
            Action::Create { parent, ref name, .. } => {
                let parent_lower_id = self.resolve_lower_id_or_panic(parent);
                let lower_lookup = LowerLookup {
                    parent: parent_lower_id,
                    name: name.clone(),
                };

                self.lookup_tracker.mark_modification(
                    view.lookup_tracker_registration.clone(),
                    Arc::new(lower_lookup)
                )
            }
            _ => {
                return;
            }
        };

        match mark_result {
            MarkResult::RepeatedMark => { /* skip */ }
            MarkResult::FirstMark => {
                view.consume_action(action);
            }
            MarkResult::RepeatedMarkModificationByOthers => {
                print!("After Modification by Others: ");
                view.consume_action(action);
            }
        }
    }

    fn resolve_view_ref(&self, view_ref: &ViewRef) -> Result<Arc<View>, String> {
        let ViewName(view_name) = view_ref else {
            return Err("ViewRef has no view name.".to_owned());
        };

        let maybe_view = self.views.get(view_name);
        let Some(view) = maybe_view else {
            return Err(format!("Failed to resolve view {}.", view_name));
        };

        Ok(view.clone())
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

    fn readdir_view(
        &self,
        view: Arc<View>,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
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

        let maybe_fd = self.inode_mapping.maybe_open_owned_fd(
            ino, OFlag::O_DIRECTORY, Mode::empty()
        );

        self.new_action(view.as_ref(), Action::DirListing { dir: ino });

        let dir_fd1 = match maybe_fd {
            Some(Ok(fd)) => fd,
            Some(Err(e)) => {
                println!("readdir: Failed to open inode {}: {}", ino.0, e);
                reply.error(Errno::from_i32(e as i32));
                return;
            }
            None => {
                println!("readdir: Inode {} not found in mapping.", ino.0);
                reply.error(Errno::ENOENT);
                return;
            }
        };

        // We need a second fd to stat entries, because the dir_fd1 is consumed
        // by the Dir iterator, and we need to stat entries relative to the
        // the directory fd.
        let dir_fd2 = nix::unistd::dup(&dir_fd1)
            .expect("Failed to dup dir fd");
        let mut dir = Dir::from_fd(dir_fd1).expect("Failed to create Dir from fd");

        // Skip the first two entries (".", "..") a few lines ahead
        // if offset is 0 or 1
        for res_entry in dir.iter().skip(offset as usize) {
            let entry = res_entry.unwrap();
            let filename = entry.file_name().to_string_lossy();

            if filename == "." || filename == ".." {
                continue;
            }

            let maybe_stat_result = nix::sys::stat::fstatat(
                dir_fd2.as_fd(),
                filename.as_ref(),
                nix::fcntl::AtFlags::empty()
            );

            let Ok(stat_result) = maybe_stat_result else {
                println!("Failed to stat entry: {}", filename);
                continue;
            };

            let view_ref = view.get_view_ref();
            let lower_id = LowerRef::from_stat_result(&stat_result, view_ref.clone());
            let maybe_fuse_ino = self.inode_mapping.lower_to_fuse(&lower_id);

            let fuse_ino = match maybe_fuse_ino {
                Some(fuse_ino) => fuse_ino,
                None => {
                    let maybe_ino = 
                        self.inode_mapping.insert_from_parent_fuse_ino_and_filename(lower_id, ino, &filename);

                    match maybe_ino {
                        Ok(fuse_ino) => {  
                            self.new_action(
                                view.as_ref(),
                                Action::InitialUse {
                                    file: fuse_ino,
                                    initial_parent: ino,
                                    initial_filename: filename.to_string()
                                }
                            );   
                            fuse_ino
                        },
                        Err(_) => {
                            println!("Failed to generate fuse inode for entry: {}", filename);
                            continue;
                        }
                    }
                }
            };
            
            let fuser_kind = stat_to_fuser_kind(&stat_result);

            if reply.add(fuse_ino, offset_of_next_entry as u64,
                         fuser_kind, filename.as_ref()) {
                break;
            }
            offset_of_next_entry += 1;
        }

        reply.ok();
    }

}

impl Filesystem for HelloFS {
    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        match self.inode_scope(parent) {
            INodeScope::NoScope => {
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
                    for (view_name, view) in &self.views {
                        if view_name != name.to_str().unwrap() {
                            continue;
                        }

                        let res = self.inode_mapping.maybe_with_path_fd(view.main_ino, |fd| {
                            nix::sys::stat::fstat(fd)
                        });

                        let stat_result = res.expect(
                            "Bug: The main dir inode should always be known.");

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
            InsideView(parent_view) => {
                // Fall through to the lower filesystem for other lookups
                let res = self.inode_mapping.maybe_with_path_fd(parent, |parent_fd| {
                    nix::sys::stat::fstatat(
                        parent_fd,
                        name,
                        nix::fcntl::AtFlags::empty()
                    )
                });

                let Some(stat_result) = res else {
                    panic!("Parent inode {} not found in mapping.", parent.0);
                };

                // view of parent becomes view of child.
                let view = parent_view;
                let view_ref = view.get_view_ref();

                let Ok(stat) = stat_result else {
                    self.new_action(
                        view.as_ref(),
                        Action::FailedLookup {
                            parent,
                            name: name.to_str().unwrap().to_string()
                        }
                    );

                    reply.error(Errno::ENOENT);
                    return;
                };

                let lower_id = LowerRef::from_stat_result(&stat, view_ref);
                let maybe_fuse_ino = self.inode_mapping.lower_to_fuse(&lower_id);

                let fuse_ino = match maybe_fuse_ino {
                    Some(fuse_ino) => fuse_ino,
                    None => {
                        let maybe_ino =
                            self.inode_mapping.insert_from_parent_fuse_ino_and_filename(lower_id, parent, name.to_str().unwrap());

                        match maybe_ino {
                            Ok(fuse_ino) => {
                                self.new_action(
                                    view.as_ref(),
                                    Action::InitialUse {
                                        file: fuse_ino,
                                        initial_parent: parent,
                                        initial_filename: name.to_str().unwrap().to_string(),
                                    }
                                );

                                fuse_ino
                            },
                            Err(_) => {
                                println!("Failed to generate fuse inode for entry: {}", name.to_str().unwrap());
                                return;
                            }
                        }
                    }
                };

                let fuser_stat = stat_to_fuser_stat(&fuse_ino, &stat);
                reply.entry(&TTL, &fuser_stat, fuser::Generation(0));
            }
        }
    }

    fn create(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        flags: i32,
        reply: fuser::ReplyCreate,
    ) {
        let InsideView(view) = self.inode_scope(parent) else {
            println!("create: Inode {} is not inside a view.", parent.0);
            reply.error(Errno::EPERM);
            return;
        };

        let oflag = OFlag::from_bits_truncate(flags);
        let mode = Mode::from_bits_truncate(mode & !umask);
        let maybe_openat_result = self.inode_mapping.maybe_with_path_fd(
            parent, |parent_fd| {
            nix::fcntl::openat(
                parent_fd.as_fd(),
                name,
                oflag | OFlag::O_CREAT | OFlag::O_CLOEXEC,
                mode
            )
        });

        let Some(openat_result) = maybe_openat_result else {
            println!("create: Parent inode {} not found in mapping.", parent.0);
            reply.error(Errno::ENOENT);
            return;
        };

        let fd = match openat_result {
            Ok(fd) => fd,
            Err(e) => {
                self.new_action(&view, Action::CreateFailed {
                    parent,
                    name: name.to_str().unwrap().to_string()
                });
                reply.error(Errno::from_i32(e as i32));
                return;
            }
        };

        let stat = match nix::sys::stat::fstat(&fd) {
            Ok(stat) => stat,
            Err(e) => {
                println!("create: Failed to fstat new file: {}", e);
                reply.error(Errno::from_i32(e as i32));
                return;
            }
        };

        let view_ref = view.get_view_ref();
        let lower_ref = LowerRef::from_stat_result(&stat, view_ref);

        let maybe_fuse_ino
            = self.inode_mapping.insert_from_parent_fuse_ino_and_filename(
            lower_ref, parent, name.to_str().unwrap());

        let fuse_ino = match maybe_fuse_ino {
            Ok(fuse_ino) => fuse_ino,
            Err(_) => {
                println!("create: Failed to generate fuse inode for new file: {}", name.to_str().unwrap());
                reply.error(Errno::ENOENT);
                return;
            }
        };

        let fh = self.open_files.insert(fd);

        self.new_action(
            &view,
            Action::Create {
                file: fuse_ino,
                parent,
                name: name.to_str().unwrap().to_string()
            }
        );

        let fuser_stat = stat_to_fuser_stat(&fuse_ino, &stat);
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
                let res = self.inode_mapping.maybe_with_path_fd(ino, |fd| {
                    nix::sys::stat::fstat(fd)
                });

                let Some(stat_result) = res else {
                    println!("Inode {} not found in mapping.", ino.0);
                    reply.error(Errno::ENOENT);
                    return;
                };

                let Ok(stat) = stat_result else {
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
        _req: &Request,
        ino: INodeNo,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        size: Option<u64>,
        atime: Option<fuser::TimeOrNow>,
        mtime: Option<fuser::TimeOrNow>,
        _ctime: Option<std::time::SystemTime>,
        fh: Option<FileHandle>,
        _crtime: Option<std::time::SystemTime>, // only used in macos
        _chgtime: Option<std::time::SystemTime>, // only used in macos
        _bkuptime: Option<std::time::SystemTime>, // only used in macos
        _flags: Option<fuser::BsdFileFlags>, // only used in macos
        reply: ReplyAttr,
    )
    {
        let InsideView(view) = self.inode_scope(ino) else {
            println!("setattr: Inode {} is not inside a view.", ino.0);
            reply.error(Errno::EPERM);
            return;
        };

        // O_RDONLY works for files and directories and is sufficient 
        // for chmod, chown, and futimens.
        let maybe_fd
            = self.inode_mapping.maybe_open_owned_fd(
                ino, nix::fcntl::OFlag::O_RDONLY, Mode::empty());

        let fd = match maybe_fd {
            Some(Ok(fd)) => fd,
            Some(Err(e)) => {
                println!("setattr: Failed to open inode {}: {}", ino.0, e);
                reply.error(Errno::from_i32(e as i32));
                return;
            }
            None => {
                panic!("Bug: setattr: Inode {} not found in mapping.", ino.0);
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
                return;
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
                return;
            }
        }

        // futimens
        if atime.is_some() || mtime.is_some() {
            let result = futimens(
                fd.as_fd(),
                &helper::maybe_timeornow_to_timespec(atime),
                &helper::maybe_timeornow_to_timespec(mtime)
            );

            if let Err(e) = result {
                println!("setattr: Failed to futimens inode {}: {}", ino.0, e);
                reply.error(Errno::from_i32(e as i32));
                return;
            }
        }

        // ftruncate
        if let Some(size) = size {
            let maybe_writable_fd = 
                self.inode_mapping.maybe_open_owned_fd(
                    ino, nix::fcntl::OFlag::O_WRONLY, Mode::empty());

            let writable_fd =match maybe_writable_fd {
                Some(Ok(fd)) => fd,
                Some(Err(e)) => {
                    println!("setattr: Failed to open writable fd for inode {}: {}", ino.0, e);
                    reply.error(Errno::from_i32(e as i32));
                    return;
                }
                None => {
                    println!("setattr: Writable fd for inode {} not found in mapping.", ino.0);
                    reply.error(Errno::ENOENT);
                    return;
                }
            };

            let size: i64 = match size.try_into() {
                Ok(s) => s,
                Err(_) => {
                    println!("setattr: Failed to convert size for inode {}", ino.0);
                    reply.error(Errno::EINVAL);
                    return;
                }
            };
            let result = ftruncate(
                writable_fd.as_fd(), size);
            if let Err(e) = result {
                println!("setattr: Failed to ftruncate inode {}: {}", ino.0, e);
                reply.error(Errno::from_i32(e as i32));
                return;
            }
        }

        let maybe_stat_result = nix::sys::stat::fstat(&fd);
        let stat_result = match maybe_stat_result {
            Ok(stat) => stat,
            Err(e) => {
                println!("setattr: Failed to fstat inode {}: {}", ino.0, e);
                reply.error(Errno::from_i32(e as i32));
                return;
            }
        };

        let fuser_stat = stat_to_fuser_stat(&ino, &stat_result);
        reply.attr(&TTL, &fuser_stat);
    }

    fn open(
        &self,
        _req: &Request,
        ino: INodeNo,
        flags: OpenFlags,
        reply: fuser::ReplyOpen,
    ) {
        let InsideView(view) = self.inode_scope(ino) else {
            println!("open: Inode {} is not inside a view.", ino.0);
            reply.opened(FileHandle(0), FopenFlags::FOPEN_DIRECT_IO);
            return;
        };

        let open_flags = OFlag::from_bits_truncate(flags.0);
        let res = self.inode_mapping.maybe_open_owned_fd(ino, open_flags, Mode::empty());

        let owned_fd = match res {
            Some(Ok(fd)) => fd,
            Some(Err(e)) => {
                println!("open: Failed to open inode {}: {}", ino.0, e);
                reply.error(Errno::from_i32(e as i32));
                return;
            }
            None => {
                println!("open: Inode {} not found in mapping.", ino.0);
                reply.error(Errno::ENOENT);
                return;
            }
        };

        let file_handle = self.open_files.insert(owned_fd);

        println!("open: Inode {} opened with file handle {} in view {:?}", ino.0, file_handle.0, view.name);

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
        _req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyData,
    ) {
        match self.inode_scope(ino) {
            INodeScope::NoScope => {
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
            INodeScope::InsideView(view) => {
                let maybe_fd = self.open_files.get(fh);

                let Some(fd) = maybe_fd else {
                    println!("read: File handle {} not found in open files.", fh.0);
                    reply.error(Errno::EBADF);
                    return;
                };

                self.new_action(&view, Action::Read { file: ino });

                // read the data into a buffer and return it
                let mut buf = vec![0u8; size as usize];
                let res = nix::sys::uio::pread(
                    fd.as_fd(), &mut buf, offset as i64);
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
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        data: &[u8],
        _write_flags: WriteFlags,
        _open_flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: fuser::ReplyWrite,
    ) {
        let InsideView(view) = self.inode_scope(_ino) else {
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

                self.new_action(&view, Action::Write { file: _ino });
            }
            Err(e) => {
                println!("write: Failed to pwrite: {}", e);
                reply.error(Errno::from_i32(e as i32));
            }
        }
    }

    fn readdir(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        if let InsideView(view) = self.inode_scope(ino){
            return self.readdir_view(view, _req, ino, _fh, offset, reply);
        }

        let mut entries = vec![
            (1, FileType::Directory, "."),
            (1, FileType::Directory, ".."),
            (2, FileType::RegularFile, "hello.txt"),
            (3, FileType::RegularFile, "stats-per-thread"),
        ];

        for entry in &self.views {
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
}

fn main() {
    let args = Args::parse();
    env_logger::init();

    let mut cfg = args.common_args.config();
    cfg.mount_options
        .extend([MountOption::RW, MountOption::FSName("hello".to_string())]);

    cfg.acl = fuser::SessionACL::All;

    let inode_mapping = InodeMapping(Mutex::new(InodeMappingData {
        lower_to_fuse: HashMap::new(),
        fuse_to_lower: HashMap::new(),
        fuse_to_lower_fd: HashMap::new(),
        next_fuse_ino: MAX_STATIC_FUSE_ENTRIES,
    }));

    let ino_tracker: ResourceTracker<LowerId> = ResourceTracker::new();
    let lookup_tracker: ResourceTracker<LowerLookup> = ResourceTracker::new();

    let names = vec!["test", "test2"];
    let views = names.into_iter().map(|name| {
        // Open dir fd
        let lower_path = std::path::Path::new(LOWER_PATH);
        let lower_fd = nix::fcntl::open(
            lower_path,
            OFlag::O_PATH | OFlag::O_CLOEXEC,
            Mode::empty()
        ).unwrap();
        let stat = nix::sys::stat::fstat(&lower_fd).unwrap();
        let view_ref = ViewName(name.to_string());
        let lower_id = LowerRef::from_stat_result(&stat, view_ref);

        // Inode mapping for the root directory of the lower filesystem
        let main_ino = inode_mapping.insert_path_fd(
            lower_id,
            lower_fd
        );
        let test_view = View {
            main_ino: main_ino,
            name: name.to_string(),
            actions: boxcar::Vec::new(),
            ino_tracker_registration: ino_tracker.register(),
            lookup_tracker_registration: lookup_tracker.register(),
        };
        (name.to_string(), Arc::new(test_view))
    }).collect::<HashMap<_, _>>();

    let fs = HelloFS {
        reads_per_thread: (0..args.common_args.n_threads)
            .map(|_| AtomicU64::new(0))
            .collect(),
        next_thread_index: AtomicUsize::new(0),

        inode_mapping: inode_mapping,
        views: views,

        open_files: OpenFiles {
            open_fds: Mutex::new(HashMap::new()),
            current_fh: AtomicU64::new(0),
        },

        ino_tracker: ino_tracker,
        lookup_tracker: lookup_tracker,
    };

    fuser::mount(fs, &args.common_args.mount_point, &cfg).unwrap();
}