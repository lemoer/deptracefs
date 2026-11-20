mod common;

use std::os::fd::OwnedFd;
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

use crate::path::{DirectoryTree, Path};
use crate::common::args::CommonArgs;

use crate::file_handler::FileHandler;
use crate::open_files::OpenFiles;
use crate::resource_tracker::{ResourceUserAllocater, ResourceUserRef};
use crate::inode_mapping::{PassthroughMapping, InodeMapping};
use crate::fs::{LowerInodeId, HelloFS};
use crate::action::Action;
use crate::logger::MyLogger;
use crate::file_types::static_dir::{StaticDir,DirEntry};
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
mod file_types;
mod path;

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

type ViewMapper = InodeMapping<Arc<dyn FileHandler>>;

struct View {
    id: ViewId,

    actions: boxcar::Vec<Arc<Action<LowerInodeId>>>,
    resource_user: ResourceUserRef,

    // We keep track of the access handles for each lower inode ID,
    // since we only want to maintain one access handle per lower
    // inode ID.
    access_handles: Mutex<HashMap<LowerInodeId, Arc<PassthroughFile>>>
}


struct FileData {
    lower_id: LowerInodeId,
    fd: Arc<Mutex<OwnedFd>>,
}

struct GlobalContext {
    // For now, we keep all FD open, so the LowerFileID is a good indicator of the file.
    // If we close the FDs, we would need a more sophisticated way to track the files,
    // since the lower file ino might be reused for different files over time, depending
    // on the lower file system.
    file_data: Mutex<HashMap<LowerInodeId, Arc<FileData>>>,

    directory_tree: DirectoryTree,
}

impl GlobalContext {
    fn new(root: LowerInodeId) -> Self {
        Self {
            file_data: Mutex::new(HashMap::new()),
            directory_tree: DirectoryTree::new(root),
            file_id_generator: FileIDGenerator::new(),
        }
    }

    fn get_file_data(&self, lower_id: LowerInodeId, path_fd: OwnedFd) -> Arc<FileData> {
        let mut file_data_lock = self.file_data.lock().unwrap();

        file_data_lock.entry(lower_id.clone()).or_insert_with(|| {
            Arc::new(FileData {
                lower_id: lower_id.clone(),
                fd: Arc::new(Mutex::new(path_fd)),
            })
        }).clone()
    }
}

impl View {
    fn consume_action(&self, action: Action<LowerInodeId>) {
        println!("View {} -> Action: {}", self.id, action);

        self.actions.push(Arc::new(action));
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

    let inode_mapping: InodeMapping<Arc<dyn FileHandler>> = InodeMapping::new();

    let am_mapping = Arc::new(inode_mapping);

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

    let global_ctx = Arc::new(GlobalContext::new(lower_id.clone()));
    let logger = MyLogger::new(global_ctx.clone());

    let file = global_ctx.get_file_data(lower_id.clone(), lower_fd);

    let am_logger = Arc::new(Mutex::new(logger));

    let open_files = Arc::new(Mutex::new(OpenFiles::new()));

    let mut root_entries = HashMap::<String, DirEntry>::new();

    let names = vec!["test", "test2"];

    for id in names {

        // Inode mapping for the root directory of the lower filesystem
        let main_ino = am_mapping.new_ino();

        let test_view = Arc::new(
            View {
                id: id.to_string(),
                actions: boxcar::Vec::new(),
                resource_user: resource_user_allocater.allocate(),
                access_handles: Mutex::new(HashMap::new()),
            }
        );

        let access_handle = PassthroughFile::new(
            main_ino,
            file.clone(),
            test_view.clone(),
            global_ctx.clone(),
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