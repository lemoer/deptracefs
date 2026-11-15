mod common;

use std::os::fd::AsFd;
use std::os::fd::OwnedFd;
use std::sync::Arc;
use std::sync::Mutex;

use std::collections::HashMap;

use clap::Parser;
use fuser::INodeNo;
use fuser::MountOption;

use nix::fcntl::OFlag;
use nix::sys::stat::Mode;

use crate::common::args::CommonArgs;

use crate::resource_tracker::AccessCase;
use crate::resource_tracker::AccessSource;
use crate::resource_tracker::ClaimCase;
use crate::resource_tracker::JustClaimedReason;
use crate::resource_tracker::LastUse;
use crate::resource_tracker::{ResourceUserAllocater, ResourceUserRef, ResourceState};
use crate::inode_mapping::{PassthroughMapping, GetKey, InodeMapping, Key};
use crate::fs::{LowerInodeId, InodeAccessHandle, ToBeDeprecated, Logger, HelloFS, ChildKey};
use crate::action::{Action, LowerRepr};

mod basic_types;
mod resource_tracker;
mod helper;
mod inode_mapping;
mod fs;
mod open_files;
mod action;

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

trait Meta: Clone + Send + Sync {}

impl<T> Meta for T
where
    T: Clone + Send + Sync,
{}

#[derive(Clone)]
struct SimpleInodeAccessHandle<K: Clone, M: Clone> {
    fd: Arc<Mutex<OwnedFd>>,
    key: K,
    meta: M, // This field is inherited to child inodes, when they are resolved.
}

impl<K: Clone, M: Clone> SimpleInodeAccessHandle<K, M> {
    fn get_meta(&self) -> M {
        self.meta.clone()
    }

    fn new(key: K, fd: OwnedFd, meta: M) -> Self {
        Self {
            fd: Arc::new(Mutex::new(fd)),
            key,
            meta: meta,
        }
    }
}

impl<K: Key, M: Clone> GetKey for SimpleInodeAccessHandle<K, M> {
    type KeyType = K;

    fn get_key(&self) -> Self::KeyType {
        self.key.clone()
    }
}


impl<K: Key + LowerRepr, M: Clone> LowerRepr for SimpleInodeAccessHandle<K, M> {
    fn lower_repr(&self) -> String {
        self.get_key().lower_repr()
    }
}

impl<K: Key + ChildKey, M: Meta> InodeAccessHandle for SimpleInodeAccessHandle<K, M> {
    type KeyType = K;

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
            key: self.get_key().child_key(lower_id),
            meta: self.get_meta(),
        })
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
}

impl ToBeDeprecated for ViewMapper {
    fn to_be_deprecated(&self) -> HashMap<ViewId, Arc<View>> {
        self.views.clone()
    }
}

struct MyLogger {
    ino_tracker: Mutex<HashMap<LowerInodeId, ResourceState>>,
    lookup_tracker: Mutex<HashMap<LowerLookup, ResourceState>>,
}

impl Logger for MyLogger {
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

impl MyLogger {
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

trait GetView {
    fn get_view(&self) -> Arc<View>;
}

impl<AH: LowerRepr + GetView> GetView for Action<AH> {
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

fn main() {
    let args = Args::parse();
    env_logger::init();

    let mut cfg = args.common_args.config();
    cfg.mount_options
        .extend([MountOption::RW, MountOption::FSName("hello".to_string())]);

    cfg.acl = fuser::SessionACL::All;

    let mut resource_user_allocater = ResourceUserAllocater::new();

    let inner_mapping = InodeMapping::new();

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
    };

    let logger = MyLogger {
        ino_tracker: Mutex::new(HashMap::new()),
        lookup_tracker: Mutex::new(HashMap::new()),
    };

    let fs = HelloFS::new(
        args.common_args.n_threads,
        inode_mapping,
        args.common_args.allow_foreign_access,
        logger,
    );

    fuser::mount(fs, &args.common_args.mount_point, &cfg).unwrap();
}