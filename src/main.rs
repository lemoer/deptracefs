mod common;

use std::sync::Arc;
use std::sync::Mutex;

use std::collections::HashMap;
use std::time::UNIX_EPOCH;

use clap::Parser;
use fuser::FileAttr;
use fuser::FileType;
use fuser::INodeNo;
use fuser::MountOption;

use nix::fcntl::OFlag;
use nix::sys::stat::Mode;

use crate::common::args::CommonArgs;

use crate::file_handler::FileHandler;
use crate::inode_mapping::MayHaveBackRef;
use crate::open_files::OpenFiles;
use crate::resource_tracker::{ResourceUserAllocater, ResourceUserRef};
use crate::inode_mapping::{PassthroughMapping, InodeMapping};
use crate::fs::{LowerInodeId, HelloFS, ChildBackRef};
use crate::action::{Action, LowerRepr};
use crate::logger::MyLogger;
use crate::static_dir::{StaticDir,DirEntry};

use crate::file_types::passthrough_file::PassthroughFile;


mod basic_types;
mod resource_tracker;
mod helper;
mod inode_mapping;
mod fs;
mod open_files;
mod action;
mod file_handler;
mod logger;
mod static_dir;
mod file_types;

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

trait MyHandler: FileHandler + MayHaveBackRef<MyFsKey> {}

impl<T> MyHandler for T
where
    T: FileHandler + MayHaveBackRef<MyFsKey>,
{}

type ViewMapper = InodeMapping<MyFsKey, Arc<dyn MyHandler>>;

struct View {
    id: ViewId,

    actions: boxcar::Vec<Arc<Action<PassthroughFile>>>,
    resource_user: ResourceUserRef,
}

impl View {
    fn consume_action(&self, action: Action<PassthroughFile>) {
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

impl ChildBackRef<MyFsKey> for PassthroughFile {
    fn child_back_ref(&self, lower_id: LowerInodeId) -> MyFsKey {
        MyFsKey {
            lower_id,
            view_id: self.get_view().id.clone(),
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

        let access_handle = PassthroughFile::new(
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