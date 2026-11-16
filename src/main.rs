mod common;

use std::os::fd::AsFd;
use std::os::fd::OwnedFd;
use std::sync::Arc;
use std::sync::Mutex;

use std::collections::HashMap;

use clap::Parser;
use fuser::FileType;
use fuser::FopenFlags;
use fuser::INodeNo;
use fuser::MountOption;

use nix::dir::Dir;
use nix::fcntl::OFlag;
use nix::sys::stat;
use nix::sys::stat::Mode;

use crate::basic_types::Location;
use crate::common::args::CommonArgs;

use crate::fs::TTL;
use crate::fs::stat_to_fuser_kind;
use crate::fs::stat_to_fuser_stat;
use crate::open_files::OpenFiles;
use crate::resource_tracker::AccessCase;
use crate::resource_tracker::AccessSource;
use crate::resource_tracker::ClaimCase;
use crate::resource_tracker::JustClaimedReason;
use crate::resource_tracker::LastUse;
use crate::resource_tracker::{ResourceUserAllocater, ResourceUserRef, ResourceState};
use crate::inode_mapping::{PassthroughMapping, MayHaveBackRef, InodeMapping};
use crate::fs::{LowerInodeId, InodeAccessHandle, ToBeDeprecated, Logger, HelloFS, ChildBackRef};
use crate::action::{Action, LowerRepr};
use crate::file_handler::FileHandler;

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

#[derive(Clone)]
struct SimpleInodeAccessHandle {
    fd: Arc<Mutex<OwnedFd>>,
    lower_id: LowerInodeId,
    view: Arc<View>,
    logger: Arc<Mutex<MyLogger>>,
    inode_mapping: Arc<Mutex<ViewMapper>>,
    open_files: Arc<Mutex<OpenFiles>>
}

impl SimpleInodeAccessHandle {
    fn new(lower_id: LowerInodeId, fd: OwnedFd, view: Arc<View>, logger: Arc<Mutex<MyLogger>>, inode_mapping: Arc<Mutex<ViewMapper>>, open_files: Arc<Mutex<OpenFiles>>) -> Self {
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

        let ino = self.inode_mapping.new_ino();
        self.inode_mapping.insert_access_handle(&child_access_handle, ino);

        self.logger.log_action(
            Action::Lookup {
                location: Location { parent: self.clone(), name: filename.to_string() },
                result: Ok(child_access_handle)
            }
        );

        Ok((ino, stat_result))
    }
}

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

        let ino = self.inode_mapping.new_ino();
        self.inode_mapping.insert_access_handle(&access_handle, ino);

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
}

struct ViewMapper {
    inode_mapping: InodeMapping<MyFsKey, SimpleInodeAccessHandle>,
    views: HashMap<ViewId, Arc<View>>,
}

type AMV = Arc<Mutex<ViewMapper>>;

impl PassthroughMapping for Arc<Mutex<ViewMapper>> {
    type InodeAccessHandleType = SimpleInodeAccessHandle;
    type BackRefType = MyFsKey;

    fn get_access_handle(&self, inode: &INodeNo) -> Option<Self::InodeAccessHandleType> {
        self.lock().unwrap().inode_mapping.get_access_handle(inode)
    }

    fn back_ref(&self, key: &<Self::InodeAccessHandleType as InodeAccessHandle>::BackRefType) -> Option<INodeNo> {
        self.lock().unwrap().inode_mapping.back_ref(key)
    }

    fn insert_access_handle(
        &self,
        access_handle: &Self::InodeAccessHandleType,
        ino: INodeNo,
    )
    {
        self.lock().unwrap().inode_mapping.insert_access_handle(access_handle, ino)
    }

    fn new_ino(&self) -> INodeNo {
        self.lock().unwrap().inode_mapping.new_ino()
    }
}

impl ToBeDeprecated for AMV {
    fn to_be_deprecated(&self) -> HashMap<ViewId, Arc<View>> {
        self.lock().unwrap().views.clone()
    }
}

struct MyLogger {
    ino_tracker: HashMap<LowerInodeId, ResourceState>,
    lookup_tracker: HashMap<LowerLookup, ResourceState>,
}

impl Logger for Arc<Mutex<MyLogger>> {
    type InodeAccessHandleType = SimpleInodeAccessHandle;
    fn log_action(&self, action: Action<Self::InodeAccessHandleType>) {
        let view_arc = action.get_view();
        let view = view_arc.as_ref();

        match action {
            Action::Read { ref file }
            | Action::DirListing { dir: ref file } => {
                let lower_id = file.lower_id.clone();
                let access_case = self.with_ino_state_locked(lower_id, |state| {
                    state.access(view.resource_user)
                });

                self.log_access(view, access_case, action, "INO: ");
            }
            Action::Write { ref file }
            | Action::SetAttributes { ref file } => {
                let lower_id = file.lower_id.clone();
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
                let parent_lower_id = location.parent.lower_id.clone();
                let access_case = self.with_lookup_state_locked(parent_lower_id, location.name.as_str(), |state| {
                    state.access(view.resource_user)
                });

                self.log_access(view, access_case, action, "LKP: ");
            }
            Action::Create { 
                ref location,
                result: Ok(ref file)
            } => {
                let parent_lower_id = location.parent.lower_id.clone();
                let lookup_claim_case = self.with_lookup_state_locked(parent_lower_id, location.name.as_str(), |state| {
                    state.claim(view.resource_user)
                });

                self.log_claim(view, lookup_claim_case, action.clone(), "LKP: ");

                let lower_id = file.lower_id.clone();
                let ino_claim_case = self.with_ino_state_locked(lower_id, |state| {
                    state.claim(view.resource_user)
                });

                self.log_claim(view, ino_claim_case, action, "INO: ");
            }
            Action::Unlink {
                ref location,
                result: Ok(())
            } => {
                let parent_lower_id = location.parent.lower_id.clone();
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

trait TMP {
    fn with_ino_state_locked<F, R>(&self, lower_id: LowerInodeId, f: F) -> R
        where F: FnOnce(&mut ResourceState) -> R;

    fn with_lookup_state_locked<F, R>(&self, parent_lower_id: LowerInodeId, name: &str, f: F) -> R
        where F: FnOnce(&mut ResourceState) -> R;

    fn log_claim(&self, view: &View, claim_case: ClaimCase, action: Action<SimpleInodeAccessHandle>, prefix: &str);

    fn log_access(&self, view: &View, access_case: AccessCase, action: Action<SimpleInodeAccessHandle>, prefix: &str);
}

impl TMP for Arc<Mutex<MyLogger>> {
    fn with_ino_state_locked<F, R>(&self, lower_id: LowerInodeId, f: F) -> R
    where F: FnOnce(&mut ResourceState) -> R {
        let mut guard = self.lock().unwrap();

        let resource_state = guard
            .ino_tracker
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

        let mut guard = self.lock().unwrap();

        let resource_state = guard
            .lookup_tracker
            .entry(lower_lookup)
            .or_insert_with(|| ResourceState::new_external());

        f(resource_state)
    }

    fn log_claim(&self, view: &View, claim_case: ClaimCase, action: Action<SimpleInodeAccessHandle>, prefix: &str) {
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

    fn log_access(&self, view: &View, access_case: AccessCase, action: Action<SimpleInodeAccessHandle>, prefix: &str) {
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
struct MyFsKey {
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

    let inner_mapping = InodeMapping::new();

    let inode_mapping = ViewMapper {
        inode_mapping: inner_mapping,
        views: HashMap::<String, Arc<View>>::new(),
    };

    let am_mapping = Arc::new(Mutex::new(inode_mapping));

    let logger = MyLogger {
        ino_tracker: HashMap::new(),
        lookup_tracker: HashMap::new(),
    };

    let am_logger = Arc::new(Mutex::new(logger));

    let open_files = Arc::new(Mutex::new(OpenFiles::new()));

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
        let lower_id = LowerInodeId::from_stat_result(&stat);

        let guard = am_mapping.lock().unwrap();
        let inner_mapping = &guard.inode_mapping;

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

        let access_handle = SimpleInodeAccessHandle::new(
            lower_id,
            lower_fd,
            test_view.clone(),
            am_logger.clone(),
            am_mapping.clone(),
            open_files.clone(),

        );

        inner_mapping.insert_access_handle(&access_handle, main_ino);

        (id.to_string(), test_view)
    }).collect::<HashMap<_, _>>();

    {
        let mut am = am_mapping.lock().unwrap();
        am.views = views;
    }

    let fs: HelloFS<Arc<Mutex<ViewMapper>>, Arc<Mutex<MyLogger>>> = HelloFS::new(
        args.common_args.n_threads,
        am_mapping,
        args.common_args.allow_foreign_access,
        am_logger,
        open_files,
    );

    fuser::mount(fs, &args.common_args.mount_point, &cfg).unwrap();
}