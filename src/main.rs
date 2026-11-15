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

impl std::fmt::Display for LowerInodeId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "LID({},{})", self.dev, self.ino)
    }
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

trait Meta: Clone + Send + Sync {}

impl<T> Meta for T
where
    T: Clone + Send + Sync,
{}

trait InodeAccessHandle: Sized {
    type KeyType: Key;
    type MetaType: Meta;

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

    fn get_meta(&self) -> Self::MetaType;

    fn new(key: Self::KeyType, fd: OwnedFd, meta: Self::MetaType) -> Self;

    fn open_child_access_handle(&self, lower_id: LowerInodeId, filename: &str) -> Result<Self, i32> ;
}

#[derive(Clone)]
struct SimpleInodeAccessHandle<K: Clone, M: Clone> {
    fd: Arc<Mutex<OwnedFd>>,
    key: K,
    meta: M, // This field is inherited to child inodes, when they are resolved.
}

impl<K: Clone, M: Clone> GetKey for SimpleInodeAccessHandle<K, M> {
    type KeyType = K;

    fn get_key(&self) -> Self::KeyType {
        self.key.clone()
    }
}

impl<K: Key + ChildKey, M: Meta> InodeAccessHandle for SimpleInodeAccessHandle<K, M> {
    type KeyType = K;
    type MetaType = M;

    fn fd_access(&self) -> Arc<Mutex<OwnedFd>> {
        self.fd.clone()
    }

    fn get_meta(&self) -> Self::MetaType {
        self.meta.clone()
    }

    fn new(key: Self::KeyType, fd: OwnedFd, meta: Self::MetaType) -> Self {
        Self {
            fd: Arc::new(Mutex::new(fd)),
            key,
            meta: meta,
        }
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
            key: self.get_key().child_key(lower_id),
            meta: self.get_meta(),
        })
    }
}

struct InodeMappingData<K, T> {
    key_to_fuse: HashMap<K, INodeNo>,
    access_handles: HashMap<INodeNo, T>,
    next_fuse_ino: u64,
}

struct InodeMapping<K, T>(Mutex<InodeMappingData<K, T>>);

trait PassthroughMapping: Send + Sync + 'static {
    type InodeAccessHandleType: GetKey;
    type KeyType;

    fn get_access_handle(&self, inode: &INodeNo) -> Option<Self::InodeAccessHandleType>;

    fn new_ino(&self) -> INodeNo;

    fn insert_access_handle(
        &self,
        access_handle: &Self::InodeAccessHandleType,
        ino: INodeNo,
    );

    fn get_ino(&self, key: &Self::KeyType) -> Option<INodeNo>;

    fn to_be_deprecated(&self) -> HashMap<ViewId, Arc<View>>;
}

trait Logger {
    type InodeAccessHandleType: InodeAccessHandle + LowerRepr;

    fn log_action(&self, action: Action<Self::InodeAccessHandleType>);
}

trait ChildKey {
    fn child_key(&self, lower_id: LowerInodeId) -> Self;
}

trait GetKey {
    type KeyType;

    fn get_key(&self) -> Self::KeyType;
}

impl<K: Key + ChildKey + 'static + LowerRepr + Clone, AH: GetKey<KeyType = K> + Clone + Send + 'static> PassthroughMapping for InodeMapping<K, AH> {
    type InodeAccessHandleType = AH;
    type KeyType = K;

    fn new_ino(&self) -> INodeNo {
        let mut mapping = self.0.lock().unwrap();
        let new_fuse_ino = INodeNo(mapping.next_fuse_ino);
        mapping.next_fuse_ino += 1;
        new_fuse_ino
    }

    fn get_ino(&self, key: &K) -> Option<INodeNo> {
        let mapping = self.0.lock().unwrap();
        mapping.key_to_fuse.get(key).cloned()
    }

    fn insert_access_handle(
        &self,
        access_handle: &Self::InodeAccessHandleType,
        ino: INodeNo,
    ) {
        let mut mapping = self.0.lock().unwrap();
        let key = access_handle.get_key();

        mapping.key_to_fuse.insert(key.clone(), ino);
        mapping.access_handles.insert(ino, access_handle.clone());
    }

    fn get_access_handle(&self, inode: &INodeNo) -> Option<AH> {
        let mapping = self.0.lock().unwrap();
        mapping.access_handles.get(inode).cloned()
    }

    fn to_be_deprecated(&self) -> HashMap<ViewId, Arc<View>> {
        HashMap::new()
    }
}

impl LowerRepr for MyFsKey {
    fn lower_repr(&self) -> String {
        format!("{}", self.lower_id)
    }
}

impl<T: Clone> GetView for SimpleInodeAccessHandle<T, Arc<View>> {
    fn get_view(&self) -> Arc<View> {
        self.meta.clone()
    }
}


struct ViewMapper {
    inode_mapping: InodeMapping<MyFsKey, SimpleInodeAccessHandle<MyFsKey, Arc<View>>>,
    views: HashMap<ViewId, Arc<View>>,

    ino_tracker: Mutex<HashMap<LowerInodeId, ResourceState>>,
    lookup_tracker: Mutex<HashMap<LowerLookup, ResourceState>>,
}

impl PassthroughMapping for ViewMapper {
    type InodeAccessHandleType = SimpleInodeAccessHandle<MyFsKey, Arc<View>>;
    type KeyType = MyFsKey;

    fn get_access_handle(&self, inode: &INodeNo) -> Option<Self::InodeAccessHandleType> {
        self.inode_mapping.get_access_handle(inode)
    }

    fn get_ino(&self, key: &<Self::InodeAccessHandleType as InodeAccessHandle>::KeyType) -> Option<INodeNo> {
        self.inode_mapping.get_ino(key)
    }

    fn insert_access_handle(
        &self,
        access_handle: &Self::InodeAccessHandleType,
        ino: INodeNo,
    )
    {
        self.inode_mapping.insert_access_handle(access_handle, ino)
    }

    fn new_ino(&self) -> INodeNo {
        self.inode_mapping.new_ino()
    }

    fn to_be_deprecated(&self) -> HashMap<ViewId, Arc<View>> {
        self.views.clone()
    }
}

impl Logger for ViewMapper {
    type InodeAccessHandleType = SimpleInodeAccessHandle<MyFsKey, Arc<View>>;
    fn log_action(&self, action: Action<Self::InodeAccessHandleType>) {
        let view_arc = action.get_view();
        let view = view_arc.as_ref();

        match action {
            Action::Read { ref file }
            | Action::DirListing { dir: ref file } => {
                let lower_id = file.get_key().lower_id;
                let access_case = self.with_ino_state_locked(lower_id, |state| {
                    state.access(view.resource_user)
                });

                self.log_access(view, access_case, action, "INO: ");
            }
            Action::Write { ref file }
            | Action::SetAttributes { ref file } => {
                let lower_id = file.get_key().lower_id;
                let claim_case = self.with_ino_state_locked(lower_id, |state| {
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
                let parent_lower_id = location.parent_access_handle.get_key().lower_id;
                let access_case = self.with_lookup_state_locked(parent_lower_id, location.name.as_str(), |state| {
                    state.access(view.resource_user)
                });

                self.log_access(view, access_case, action, "LKP: ");
            }
            Action::Create { 
                ref location,
                result: Ok(ref file)
            } => {
                let parent_lower_id = location.parent_access_handle.get_key().lower_id;
                let lookup_claim_case = self.with_lookup_state_locked(parent_lower_id, location.name.as_str(), |state| {
                    state.claim(view.resource_user)
                });

                self.log_claim(view, lookup_claim_case, action.clone(), "LKP: ");

                let lower_id = file.get_key().lower_id;
                let ino_claim_case = self.with_ino_state_locked(lower_id, |state| {
                    state.claim(view.resource_user)
                });

                self.log_claim(view, ino_claim_case, action, "INO: ");
            }
            Action::Unlink {
                ref location,
                result: Ok(())
            } => {
                let parent_lower_id = location.parent_access_handle.get_key().lower_id;
                let claim_result = self.with_lookup_state_locked(parent_lower_id, location.name.as_str(), |state| {
                    state.claim(view.resource_user)
                });

                self.log_claim(view, claim_result, action, "LKP: ");
            }
            _ => {
                return;
            }
        };
    }
}

impl ViewMapper {
    fn with_ino_state_locked<F, R>(&self, lower_id: LowerInodeId, f: F) -> R
    where F: FnOnce(&mut ResourceState) -> R {
        let mut guard = self.ino_tracker.lock().unwrap();

        let resource_state = guard
            .entry(lower_id)
            .or_insert_with(|| ResourceState::new_external()); // if this file existed before, we must not have seen it before.

        f(resource_state)
    }

    fn with_lookup_state_locked<F, R>(&self, parent_lower_id: LowerInodeId, name: &str, f: F) -> R
    where F: FnOnce(&mut ResourceState) -> R {
        let lower_lookup = LowerLookup {
            parent: parent_lower_id,
            name: name.to_string(),
        };

        let mut guard = self.lookup_tracker.lock().unwrap();

        let resource_state = guard
            .entry(lower_lookup)
            .or_insert_with(|| ResourceState::new_external());

        f(resource_state)
    }

    fn log_claim(&self, view: &View, claim_case: ClaimCase, action: Action<SimpleInodeAccessHandle<MyFsKey, Arc<View>>>, prefix: &str) {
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

    fn log_access(&self, view: &View, access_case: AccessCase, action: Action<SimpleInodeAccessHandle<MyFsKey, Arc<View>>>, prefix: &str) {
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

    actions: boxcar::Vec<Arc<Action<SimpleInodeAccessHandle<MyFsKey, Arc<View>>>>>,
    resource_user: ResourceUserRef,
}

impl View {
    fn consume_action(&self, action: Action<SimpleInodeAccessHandle<MyFsKey, Arc<View>>>) {
        println!("View {} -> Action: {}", self.id, action);

        self.actions.push(Arc::new(action));
    }
}

trait LowerRepr {
    fn lower_repr(&self) -> String;
}

impl<T: GetKey> LowerRepr for T
where
    T::KeyType: LowerRepr
{
    fn lower_repr(&self) -> String {
        self.get_key().lower_repr()
    }
}

impl<T: LowerRepr, E: std::fmt::Debug> LowerRepr for Result<T, E>
where
    T: LowerRepr
{
    fn lower_repr(&self) -> String {
        match self {
            Ok(t) => t.lower_repr(),
            Err(e) => format!("Err({:?})", e),
        }
    }
}

#[derive(Clone)]
struct LocationAccessHandle<AH: InodeAccessHandle> {
    parent_access_handle: AH,
    name: String,
}

fn to_location_access<AH: InodeAccessHandle>(from: AH, name: String) -> LocationAccessHandle<AH> {
    LocationAccessHandle {
        parent_access_handle: from,
        name: name,
    }
}

impl<AH: InodeAccessHandle + LowerRepr> fmt::Display for LocationAccessHandle<AH> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.parent_access_handle.lower_repr(), self.name)
    }
}

trait GetView {
    fn get_view(&self) -> Arc<View>;
}

type OkOrErrno = Result<(), i32>;
type AHOrNothing<AH> = Result<AH, ()>;
type AHOrErrno<AH> = Result<AH, i32>;

#[derive(Clone)]
enum Action<AH: InodeAccessHandle + LowerRepr> {
    Lookup { location: LocationAccessHandle<AH>, result: AHOrNothing<AH> },
    Create { location: LocationAccessHandle<AH>, result: AHOrErrno<AH> },
    Unlink { location: LocationAccessHandle<AH>, result: OkOrErrno },
    Read { file: AH },
    Write { file: AH },
    DirListing { dir: AH },
    SetAttributes { file: AH },
    Rename { file: AH, new_name: String },
    Move { file: AH, new_parent: AH },
}

impl<AH: InodeAccessHandle + LowerRepr + GetView> GetView for Action<AH> {
    fn get_view(&self) -> Arc<View> {
        let action_handle = match self {
            Action::Lookup { location, .. } => &location.parent_access_handle,
            Action::Create { location, .. } => &location.parent_access_handle,
            Action::Unlink { location, .. } => &location.parent_access_handle,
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

impl<AH: InodeAccessHandle + LowerRepr> fmt::Display for Action<AH> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Action::Lookup { location, result } => {
                write!(f, "Lookup {} -> {}", location, result.lower_repr())
            }
            Action::Read { file } => {
                write!(f, "Read {{ file: {} }}", file.lower_repr())
            }
            Action::Write { file } => {
                write!(f, "Write {{ file: {} }}", file.lower_repr())
            }
            Action::Rename { file, new_name } => {
                write!(f, "Rename {{ file: {}, new_name: {} }}", file.lower_repr(), new_name)
            }
            Action::Create { location, result } => {
                write!(f, "Create {} -> {}", location, result.lower_repr())
            }
            Action::Move { file, new_parent } => {
                write!(f, "Move {{ file: {}, new_parent: {} }}", file.lower_repr(), new_parent.lower_repr())
            }
            Action::DirListing { dir } => {
                write!(f, "DirListing {{ dir: {} }}", dir.lower_repr())
            }
            Action::SetAttributes { file } => {
                write!(f, "SetAttributes {{ file: {} }}", file.lower_repr())
            }
            Action::Unlink { location, result } => {
                write!(f, "Unlink {} -> {:?}", location , result)
            }
        }
    }
}

struct HelloFS<T: PassthroughMapping> {
    reads_per_thread: Vec<AtomicU64>,
    next_thread_index: AtomicUsize,

    inode_mapping: T,

    open_files: OpenFiles,

    allow_foreign_access: bool,
    fuse_uid: nix::unistd::Uid,
    fuse_gid: nix::unistd::Gid,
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

impl<T: PassthroughMapping<InodeAccessHandleType = AH, KeyType = K> + Logger<InodeAccessHandleType = AH>, AH, K> HelloFS<T>
where
    AH: Clone + GetKey<KeyType = K> + InodeAccessHandle<KeyType = K>,
    K: ChildKey + LowerRepr,
{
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
                self.inode_mapping.log_action(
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

        self.inode_mapping.log_action(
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

        self.inode_mapping.log_action(Action::DirListing { dir: access_handle });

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

impl<T: PassthroughMapping<InodeAccessHandleType = AH, KeyType = K> + Logger<InodeAccessHandleType = AH>, AH, K> Filesystem for HelloFS<T>
where
    AH: Clone + GetKey<KeyType = K> + InodeAccessHandle<KeyType = K>,
    K: ChildKey + LowerRepr,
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
                self.inode_mapping.log_action(Action::Create {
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

        self.inode_mapping.log_action(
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
                &helper::maybe_timeornow_to_timespec(atime),
                &helper::maybe_timeornow_to_timespec(mtime)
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

        self.inode_mapping.log_action(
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

                self.inode_mapping.log_action(Action::Read { file: access_handle });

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

                self.inode_mapping.log_action(Action::Write { file: access_handle });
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
                self.inode_mapping.log_action(
                    Action::Unlink {
                        location: location_access_handle,
                        result: Ok(())
                    }
                );
                reply.ok();
            },
            Err(errno) => {
                self.inode_mapping.log_action(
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

fn main() {
    let args = Args::parse();
    env_logger::init();

    let mut cfg = args.common_args.config();
    cfg.mount_options
        .extend([MountOption::RW, MountOption::FSName("hello".to_string())]);

    cfg.acl = fuser::SessionACL::All;

    let mut resource_user_allocater = ResourceUserAllocater::new();

    let inner_mapping = InodeMapping(Mutex::new(InodeMappingData {
            key_to_fuse: HashMap::new(),
            access_handles: HashMap::new(),
            next_fuse_ino: MAX_STATIC_FUSE_ENTRIES,
        }));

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
        let main_ino = inner_mapping.new_ino();

        let test_view = Arc::new(
            View {
                main_ino: main_ino,
                id: id.to_string(),
                actions: boxcar::Vec::new(),
                resource_user: resource_user_allocater.allocate()
            }
        );

        let access_handle = SimpleInodeAccessHandle::new(MyFsKey {
                lower_id: lower_id,
                view_id: view_id.clone(),
        }, lower_fd, test_view.clone());

        inner_mapping.insert_access_handle(&access_handle, main_ino);

        (id.to_string(), test_view)
    }).collect::<HashMap<_, _>>();

    let inode_mapping = ViewMapper {
        inode_mapping: inner_mapping,

        views: views,

        ino_tracker: Mutex::new(HashMap::new()),
        lookup_tracker: Mutex::new(HashMap::new()),
    };

    let fs = HelloFS {
        reads_per_thread: (0..args.common_args.n_threads)
            .map(|_| AtomicU64::new(0))
            .collect(),
        next_thread_index: AtomicUsize::new(0),

        inode_mapping: inode_mapping,

        open_files: OpenFiles {
            open_fds: Mutex::new(HashMap::new()),
            current_fh: AtomicU64::new(0),
        },

        allow_foreign_access: args.common_args.allow_foreign_access,
        fuse_gid: nix::unistd::Gid::current(),
        fuse_uid: nix::unistd::Uid::current(),
    };

    fuser::mount(fs, &args.common_args.mount_point, &cfg).unwrap();
}