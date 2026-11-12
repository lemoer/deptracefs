mod common;

use std::fmt;
use std::fmt::Display;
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

use crate::INodeScope::InsideView;
use crate::common::args::CommonArgs;

use crate::resource_tracker::AccessCase;
use crate::resource_tracker::AccessSource;
use crate::resource_tracker::ClaimCase;
use crate::resource_tracker::JustClaimedReason;
use crate::resource_tracker::LastUse;
use crate::resource_tracker::{ResourceUserAllocater, ResourceUserRef, ResourceState};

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

type ViewId = String;

#[derive(Eq, Hash, PartialEq, Clone, Debug)]
struct LowerInodeId {
    dev: u64,
    ino: u64
}

impl LowerInodeId {
    fn from_stat_result(stat: &stat::FileStat) -> Self {
        LowerInodeId {
            dev: stat.st_dev,
            ino: stat.st_ino,
        }
    }
}

#[derive(Eq, Hash, PartialEq, Clone)]
struct LowerLookup {
    parent: LowerInodeId,
    name: String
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

trait Key: Clone + Send + Sync + std::fmt::Debug + std::fmt::Display + std::hash::Hash + Eq {}

impl<T> Key for T
where
    T: Clone + Send + Sync + std::fmt::Debug
        + std::fmt::Display + std::hash::Hash + Eq,
{}

trait InodeAccessHandle {
    type KeyType: Key;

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

    fn get_key(&self) -> Self::KeyType;

    fn new(key: Self::KeyType, fd: OwnedFd) -> Self;
}

#[derive(Clone)]
struct SimpleInodeAccessHandle<K: Clone> {
    fd: Arc<Mutex<OwnedFd>>,
    key: K
}

impl<K: Key> InodeAccessHandle for SimpleInodeAccessHandle<K> {
    type KeyType = K;

    fn fd_access(&self) -> Arc<Mutex<OwnedFd>> {
        self.fd.clone()
    }

    fn get_key(&self) -> Self::KeyType {
        self.key.clone()
    }

    fn new(key: Self::KeyType, fd: OwnedFd) -> Self {
        Self {
            fd: Arc::new(Mutex::new(fd)),
            key
        }
    }
}

struct InodeMappingData<T: InodeAccessHandle> {
    key_to_fuse: HashMap<T::KeyType, INodeNo>,
    access_handles: HashMap<INodeNo, T>,
    next_fuse_ino: u64,
}

struct InodeMapping<T: InodeAccessHandle>(Mutex<InodeMappingData<T>>);

impl<T: InodeAccessHandle> InodeMapping<T> {

    fn key_to_fuse(&self, key: &T::KeyType) -> Option<INodeNo> {
        let mapping = self.0.lock().unwrap();
        return mapping.key_to_fuse.get(key).cloned();
    }

    fn get_or_insert_child(
        &self,
        parent: &T,
        key: &T::KeyType,
        filename: &str
    ) -> Result<INodeNo, nix::errno::Errno> {
        if let Some(fuse_ino)
            = self.key_to_fuse(key) {
            return Ok(fuse_ino);
        }
        self.insert_child(parent, key, filename)
    }

    fn insert_child(
        &self,
        parent: &T,
        key: &T::KeyType,
        filename: &str
    ) -> Result<INodeNo, nix::errno::Errno> {
        let maybe_fd = parent.with_path_fd(|parent_fd| {
            nix::fcntl::openat(
                parent_fd.as_fd(),
                filename,
                OFlag::O_PATH | OFlag::O_CLOEXEC,
                Mode::empty()
            )
        });

        let Ok(fd) = maybe_fd else {
            return Err(maybe_fd.unwrap_err());
        };

        Ok(self.insert_path_fd(key, fd))
    }

    fn insert_path_fd(
        &self,
        key: &T::KeyType,
        fd: OwnedFd
    ) -> INodeNo {
        let mut mapping = self.0.lock().unwrap();

        let new_fuse_ino = INodeNo(mapping.next_fuse_ino);
        mapping.next_fuse_ino += 1;
        mapping.key_to_fuse
            .entry(key.clone())
            .or_insert(new_fuse_ino);
        mapping.access_handles.insert(new_fuse_ino, T::new(
            key.clone(),
            fd,
        ));
        new_fuse_ino
    }
}

trait PassthroughMapping: Send + Sync + 'static {
    type InodeAccessHandleType: InodeAccessHandle;

    fn get_access_handle(&self, inode: &INodeNo) -> Option<Self::InodeAccessHandleType>;
    fn resolve_child(&self, parent_handle: &Self::InodeAccessHandleType, filename: &str) -> Result<(INodeNo, stat::FileStat), nix::errno::Errno>;
}

trait ChildKey {
    fn child_key(&self, lower_id: LowerInodeId) -> Self;
}

impl<K: Key + ChildKey + 'static> PassthroughMapping for InodeMapping<SimpleInodeAccessHandle<K>> {
    type InodeAccessHandleType = SimpleInodeAccessHandle<K>;

    fn get_access_handle(&self, inode: &INodeNo) -> Option<SimpleInodeAccessHandle<K>> {
        let mapping = self.0.lock().unwrap();
        mapping.access_handles.get(inode).cloned()
    }

    fn resolve_child(
        &self,
        parent_handle: &SimpleInodeAccessHandle<K>,
        filename: &str
    ) -> Result<(INodeNo, stat::FileStat), nix::errno::Errno> {
        let stat_result = parent_handle.fstat_child(filename)?;

        let lower_id = LowerInodeId::from_stat_result(&stat_result);

        let maybe_ino
            = self.get_or_insert_child(
                &parent_handle,
                &parent_handle.get_key().child_key(lower_id),
                &filename
            );
        let Ok(ino) = maybe_ino else {
            // TODO: is this the correct error to return when we fail to get or insert the child?
            return Err(nix::errno::Errno::ENOENT);
        };

        Ok((ino, stat_result))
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
    id: ViewId,

    actions: boxcar::Vec<Arc<Action>>,
    resource_user: ResourceUserRef,
}

impl View {
    fn consume_action(&self, action: Action) {
        println!("View {} -> Action: {}", self.id, action);

        self.actions.push(Arc::new(action));
    }
}

#[derive(Clone, PartialEq, Eq)]
struct FileLocation {
    parent: INodeNo,
    name: String,
}

impl Display for FileLocation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{{ parent: {}, name: {} }}", self.parent.0, self.name)
    }
}

type InodeOrNothing = Result<INodeNo, ()>;
type InodeOrErrno = Result<INodeNo, i32>;
type OkOrErrno = Result<(), i32>;

#[derive(Clone, PartialEq, Eq)]
enum Action {
    Lookup { location: FileLocation, result: InodeOrNothing },
    Create { location: FileLocation, result: InodeOrErrno },
    Unlink { location: FileLocation, result: OkOrErrno },
    Read { file: INodeNo },
    Write { file: INodeNo },
    DirListing { dir: INodeNo },
    SetAttributes { file: INodeNo },
    Rename { file: INodeNo, new_name: String },
    Move { file: INodeNo, new_parent: INodeNo },
}

impl fmt::Display for Action {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Action::Lookup { location, result } => {
                write!(f, "Lookup {} -> {:?}", location, result)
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
            Action::Create { location, result } => {
                write!(f, "Create {} -> {:?}", location, result)
            }
            Action::Move { file, new_parent } => {
                write!(f, "Move {{ file: {}, new_parent: {} }}", file.0, new_parent.0)
            }
            Action::DirListing { dir } => {
                write!(f, "DirListing {{ dir: {} }}", dir.0)
            }
            Action::SetAttributes { file } => {
                write!(f, "SetAttributes {{ file: {} }}", file.0)
            }
            Action::Unlink { location, result } => {
                write!(f, "Unlink {} -> {:?}", location , result)
            }
        }
    }
}

type KeyOf<T> = <<T as PassthroughMapping>::InodeAccessHandleType as InodeAccessHandle>::KeyType;

struct HelloFS<T: PassthroughMapping> {
    reads_per_thread: Vec<AtomicU64>,
    next_thread_index: AtomicUsize,

    inode_mapping: T,
    views: HashMap<ViewId, Arc<View>>,

    open_files: OpenFiles,

    ino_tracker: Mutex<HashMap<LowerInodeId, ResourceState>>,
    lookup_tracker: Mutex<HashMap<LowerLookup, ResourceState>>,

    fuse_uid: nix::unistd::Uid,
    fuse_gid: nix::unistd::Gid,
}

enum INodeScope<T: InodeAccessHandle> {
    NoScope,
    InsideView(Arc<View>, T),
}

#[derive(Hash, Eq, PartialEq, Clone, Debug)]
struct MyFsKey {
    lower_id: LowerInodeId,
    view_id: ViewId,
}

impl ChildKey for MyFsKey {
    fn child_key(&self, lower_id: LowerInodeId) -> Self {
        MyFsKey {
            lower_id,
            view_id: self.view_id.clone(),
        }
    }
}

impl std::fmt::Display for MyFsKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "MyFsKey {{ lower_id: {:?}, view_id: {} }}", self.lower_id, self.view_id)
    }
}

impl HelloFS<InodeMapping<SimpleInodeAccessHandle<MyFsKey>>> {

    fn inode_scope(&self, req: &Request, ino: INodeNo) -> INodeScope<SimpleInodeAccessHandle<MyFsKey>> {
        let Some(access_handle) = self.inode_mapping.get_access_handle(&ino)
        else {
            return INodeScope::NoScope;
        };

        self.assert_same_rights(req, ino);

        match self.resolve_view_id(&access_handle.get_key().view_id) {
            Ok(view) => INodeScope::InsideView(view, access_handle),
            Err(err) => panic!("Bug: {}", err),
        }
    }

    fn resolve_lower_id_or_panic(&self, ino: INodeNo) -> LowerInodeId {
        let access_handle = self.inode_mapping.get_access_handle(&ino).expect(
            "Bug: lower id could not be resolved."
        );

        access_handle.get_key().lower_id
    }

    fn with_ino_state_locked<F, R>(&self, ino: INodeNo, f: F) -> R
    where F: FnOnce(&mut ResourceState) -> R {
        let lower_id = self.resolve_lower_id_or_panic(ino);

        let mut guard = self.ino_tracker.lock().unwrap();

        let resource_state = guard
            .entry(lower_id)
            .or_insert_with(|| ResourceState::new_external()); // if this file existed before, we must not have seen it before.

        f(resource_state)
    }

    fn with_lookup_state_locked<F, R>(&self, location: &FileLocation, f: F) -> R
    where F: FnOnce(&mut ResourceState) -> R {
        let parent_lower_id = self.resolve_lower_id_or_panic(location.parent);
        let lower_lookup = LowerLookup {
            parent: parent_lower_id,
            name: location.name.clone(),
        };

        let mut guard = self.lookup_tracker.lock().unwrap();

        let resource_state = guard
            .entry(lower_lookup)
            .or_insert_with(|| ResourceState::new_external());

        f(resource_state)
    }

    fn log_claim(&self, view: &View, claim_case: ClaimCase, action: Action, prefix: &str) {
        match claim_case {
            ClaimCase::AlreadyClaimed => { /* skip */ }
            ClaimCase::JustClaimed { reason, .. } => {
                print!("{}", prefix);
                match reason {
                    JustClaimedReason::TransferFrom { user, last_use_before_transfer } => {
                        if let LastUse::InOlderRevision = last_use_before_transfer {
                            print!("JUMP: ");
                        }
                        print!("Claimed after transfer from user {:?} with last use {:?}: ", user, last_use_before_transfer);
                    }
                    JustClaimedReason::Reclaim => {
                        print!("Reclaimed after read by other users: ");
                    }
                    JustClaimedReason::InitialClaim => {
                        print!("Initial claim: ");
                    }
                }
                view.consume_action(action);
            }
        }
    }

    fn log_access(&self, view: &View, access_case: AccessCase, action: Action, prefix: &str) {
        match access_case {
            AccessCase::AccessOther { last_use: LastUse::InRecentRevision, .. } => {
                /* skip */
            }
            AccessCase::AccessOther { source, last_use } => {
                print!("{}", prefix);
                if let LastUse::InOlderRevision = last_use {
                    print!("JUMP: ");
                }
                match source {
                    AccessSource::ExternalAccess => {
                        print!("External access: ");
                    }
                    AccessSource::ForeignOwnerAccess { owner } => {
                        print!("Foreign owner access by {:?}: ", owner);
                    }
                }
                view.consume_action(action);
            }
            AccessCase::AccessClaimed => {
                /* skip */
            }
        }
    }

    fn new_action(&self, view: &View, action: Action) {
        match action {
            Action::Read { file: ino }
            | Action::DirListing { dir: ino } => {
                let access_case = self.with_ino_state_locked(ino, |state| {
                    state.access(view.resource_user)
                });

                self.log_access(view, access_case, action, "INO: ");

            }
            Action::Write { file: ino } 
            | Action::SetAttributes { file: ino } => {
                let claim_case = self.with_ino_state_locked(ino, |state| {
                    state.claim(view.resource_user)
                });

                self.log_claim(view, claim_case, action, "INO: ");
            }
            Action::Lookup {
                ref location,
                result: _
            } | Action::Unlink {
                ref location,
                result: Err(_)
            } => {
                let access_case = self.with_lookup_state_locked(location, |state| {
                    state.access(view.resource_user)
                });

                self.log_access(view, access_case, action, "LKP: ");
            }
            Action::Create { 
                ref location,
                result: Ok(ino)
            } => {
                let lookup_claim_case = self.with_lookup_state_locked(location, |state| {
                    state.claim(view.resource_user)
                });

                self.log_claim(view, lookup_claim_case, action.clone(), "LKP: ");

                let ino_claim_case = self.with_ino_state_locked(ino, |state| {
                    state.claim(view.resource_user)
                });

                self.log_claim(view, ino_claim_case, action, "INO: ");
            }
            Action::Unlink {
                ref location,
                result: Ok(())
            } => {
                let claim_result = self.with_lookup_state_locked(location, |state| {
                    state.claim(view.resource_user)
                });

                self.log_claim(view, claim_result, action, "LKP: ");
            }
            _ => {
                return;
            }
        };
    }

    fn resolve_view_id(&self, view_id: &ViewId) -> Result<Arc<View>, String> {
        let maybe_view = self.views.get(view_id);
        let Some(view) = maybe_view else {
            return Err(format!("Failed to resolve view {}.", view_id));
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

    fn resolve_child_inode(
        &self,
        parent_handle: &SimpleInodeAccessHandle<MyFsKey>,
        parent_ino: INodeNo,
        view: &View,
        filename: &str
    ) -> Result<(INodeNo, stat::FileStat), String> {
        let resolve_result = self.inode_mapping.resolve_child(parent_handle, filename);

        let location = FileLocation {
            parent: parent_ino,
            name: filename.to_string(),
        };

        let Ok((fuse_ino, stat_result)) = resolve_result else {
            self.new_action(
                view,
                Action::Lookup {
                    location,
                    result: Err(())
                }
            );
            return Err(format!("Failed to resolve entry: {}", filename));
        };

        self.new_action(
            view,
            Action::Lookup {
                location,
                result: Ok(fuse_ino)
            }
        );

        Ok((fuse_ino, stat_result))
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

        let Some(access_handle) = self.inode_mapping.get_access_handle(&ino)
        else {
            println!("readdir: Inode {} not found in mapping.", ino.0);
            reply.error(Errno::ENOENT);
            return;
        };

        let maybe_fd = access_handle.open_owned_fd(
            OFlag::O_DIRECTORY, Mode::empty()
        );

        self.new_action(view.as_ref(), Action::DirListing { dir: ino });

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
                    &access_handle,
                    ino,
                    &view,
                    &filename
            ).expect("Failed to resolve child inode.");

            let fuser_kind = stat_to_fuser_kind(&stat_result);

            if reply.add(fuse_ino, offset_of_next_entry as u64,
                         fuser_kind, filename.as_ref()) {
                break;
            }
            offset_of_next_entry += 1;
        }

        reply.ok();
    }

    fn assert_same_rights(&self, req: &Request, ino: INodeNo) {
        let uid = req.uid();
        let gid = req.gid();
        
        assert!(self.fuse_uid == nix::unistd::Uid::from_raw(uid),
            "process with user {} tried to access inode {}, but we run with user {}", uid, ino.0, self.fuse_uid);
        assert!(self.fuse_gid == nix::unistd::Gid::from_raw(gid),
            "process with gid {} tried to access inode {}, but we run with group {}", gid, ino.0, self.fuse_gid);
    }
}

impl Filesystem for HelloFS<InodeMapping<SimpleInodeAccessHandle<MyFsKey>>>
{
    fn lookup(&self, req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        match self.inode_scope(req, parent) {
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
            InsideView(parent_view, parent_handle) => {
                let filename_lossy = name.to_string_lossy();

                let Ok((fuse_ino, stat_result)) 
                    = self.resolve_child_inode(
                        &parent_handle,
                        parent,
                        &parent_view,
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
        let InsideView(view, parent_handle)
            = self.inode_scope(req, parent)
        else {
            println!("create: Inode {} is not inside a view.", parent.0);
            reply.error(Errno::EPERM);
            return;
        };

        let location = FileLocation {
            parent,
            name: name.to_str().unwrap().to_string()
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

        let fd = match openat_result {
            Ok(fd) => fd,
            Err(e) => {
                self.new_action(&view, Action::Create {
                    location,
                    result: Err(e as i32)
                });
                reply.error(Errno::from_i32(e as i32));
                return;
            }
        };

        let (fuse_ino, stat) = match self.inode_mapping.resolve_child(&parent_handle, name.to_str().unwrap()) {
            Ok(res) => res,
            Err(e) => {
                println!("create: Failed to resolve just created child: {}", e);
                reply.error(Errno::from_i32(e as i32));
                return;
            }
        };

        let fh = self.open_files.insert(fd);

        self.new_action(
            &view,
            Action::Create {
                location,
                result: Ok(fuse_ino)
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
        let InsideView(view, access_handle) = self.inode_scope(req, ino) else {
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
                return;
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

            self.new_action(
                &view,
                Action::SetAttributes { file: ino }
            );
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

            self.new_action(
                &view,
                Action::SetAttributes { file: ino }
            );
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

            self.new_action(
                &view,
                Action::SetAttributes { file: ino }
            );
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

            self.new_action(
                &view,
                Action::SetAttributes { file: ino }
            );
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
        req: &Request,
        ino: INodeNo,
        flags: OpenFlags,
        reply: fuser::ReplyOpen,
    ) {
        let InsideView(view, access_handle)
            = self.inode_scope(req, ino)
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
                return;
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
        match self.inode_scope(req, ino) {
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
            INodeScope::InsideView(view, _) => {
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
        let InsideView(view, _) = self.inode_scope(req, _ino) else {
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
        req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        if let InsideView(view, _) = self.inode_scope(req, ino){
            return self.readdir_view(view, req, ino, _fh, offset, reply);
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

    fn unlink(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        reply: ReplyEmpty,
    ) {
        let InsideView(view, parent_access_handle) =
            self.inode_scope(req, parent)
        else {
            // outside of views, we do not support unlink.
            reply.error(Errno::ENOTSUP);
            return;
        };

        let location = FileLocation {
            parent,
            name: name.to_str().unwrap().to_string(),
        };

        let result = parent_access_handle.with_path_fd(|dirfd| {
            nix::unistd::unlinkat(
                dirfd,
                name,
                nix::unistd::UnlinkatFlags::NoRemoveDir
            )
        });

        match result {
            Ok(()) => {
                self.new_action(
                    &view,
                    Action::Unlink {
                        location,
                        result: Ok(())
                    }
                );
                reply.ok();
            },
            Err(errno) => {
                self.new_action(
                    &view,
                    Action::Unlink {
                        location,
                        result: Err(errno as i32)
                    }
                );
                reply.error(Errno::from_i32(errno as i32));
            }
        }
    }
}

fn main() {
    let args = Args::parse();
    env_logger::init();

    let mut cfg = args.common_args.config();
    cfg.mount_options
        .extend([MountOption::RW, MountOption::FSName("hello".to_string())]);

    cfg.acl = fuser::SessionACL::All;

    let inode_mapping: InodeMapping<SimpleInodeAccessHandle<MyFsKey>> = InodeMapping(Mutex::new(InodeMappingData {
        key_to_fuse: HashMap::new(),
        access_handles: HashMap::new(),
        next_fuse_ino: MAX_STATIC_FUSE_ENTRIES,
    }));

    let mut resource_user_allocater = ResourceUserAllocater::new();

    let names = vec!["test", "test2"];
    let views = names.into_iter().map(|id| {
        // Open dir fd
        let lower_path = std::path::Path::new(LOWER_PATH);
        let lower_fd = nix::fcntl::open(
            lower_path,
            OFlag::O_PATH | OFlag::O_CLOEXEC,
            Mode::empty()
        ).unwrap();
        let stat = nix::sys::stat::fstat(&lower_fd)
            .expect(&format!("Could not stat lower path {}", LOWER_PATH));
        let view_id = id.to_string();
        let lower_id = LowerInodeId::from_stat_result(&stat);

        // Inode mapping for the root directory of the lower filesystem
        let main_ino = inode_mapping.insert_path_fd(
            &MyFsKey {
                lower_id: lower_id,
                view_id: view_id.clone(),
            },
            lower_fd
        );
        let test_view = View {
            main_ino: main_ino,
            id: id.to_string(),
            actions: boxcar::Vec::new(),
            resource_user: resource_user_allocater.allocate()
        };
        (id.to_string(), Arc::new(test_view))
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

        ino_tracker: Mutex::new(HashMap::new()),
        lookup_tracker: Mutex::new(HashMap::new()),

        fuse_gid: nix::unistd::Gid::current(),
        fuse_uid: nix::unistd::Uid::current(),
    };

    fuser::mount(fs, &args.common_args.mount_point, &cfg).unwrap();
}