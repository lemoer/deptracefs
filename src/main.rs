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

use crate::directory_tree::DirectoryTree;
use crate::file_id::{FileRef, FileIDGenerator};
use crate::common::args::CommonArgs;

use crate::file_handler::FileHandler;
use crate::open_files::OpenFiles;
use crate::resource_tracker::{ResourceUserAllocater, ResourceUserRef};
use crate::inode_mapping::{PassthroughMapping, InodeMapping};
use crate::fs::{LowerInodeId, HelloFS};
use crate::action::Action;
use crate::action_processor::MyActionProcessor;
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
mod action_processor;
mod file_types;
mod file_id;
mod directory_tree;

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

    actions: boxcar::Vec<Arc<Action>>,
    resource_user: ResourceUserRef,

    // We keep track of the access handles for each lower inode ID,
    // since we only want to maintain one access handle per lower
    // inode ID.
    access_handles: Mutex<HashMap<LowerInodeId, Arc<PassthroughFile>>>
}


struct FileData {
    // A file can be currently in mutliple locations due to hardlinks
    file_ref: FileRef,

    lower_id: LowerInodeId,
    fd: Arc<Mutex<OwnedFd>>,
}

struct GlobalContext {
    // For now, we keep all FD open, so the LowerFileID is a good indicator of the file.
    // If we close the FDs, we would need a more sophisticated way to track the files,
    // since the lower file ino might be reused for different files over time, depending
    // on the lower file system.
    file_data: Mutex<HashMap<LowerInodeId, Arc<FileData>>>,
    root_file: Arc<FileData>,

    directory_tree: DirectoryTree,
    file_id_generator: FileIDGenerator,
}

impl GlobalContext {
    fn new(root: LowerInodeId, root_fd: OwnedFd) -> Self {
        let root_file = Arc::new(FileData {
            file_ref: FileRef::Root,
            lower_id: root.clone(),
            fd: Arc::new(Mutex::new(root_fd)),
        });

        Self {
            file_data: Mutex::new(HashMap::new()),
            root_file,
            directory_tree: DirectoryTree::new(root),
            file_id_generator: FileIDGenerator::new(),
        }
    }

    fn get_file_data(
        &self,
        parent_lower_id: LowerInodeId,
        name: &str,
        lower_id: LowerInodeId,
        path_fd: OwnedFd
    ) -> Arc<FileData> {
        let mut file_data_lock = self.file_data.lock().unwrap();

        file_data_lock.entry(lower_id.clone()).or_insert_with(|| {
            let maybe_first_known_path = self.directory_tree.get_path(
                parent_lower_id.clone(),
                name
            );

            let first_known_path = maybe_first_known_path
                .expect("Parent unlinked before file id could be generated.");

            let file_ref = self.file_id_generator.generate_file_id(first_known_path);

            println!("Generated file_ref: {}", file_ref);

            Arc::new(FileData {
                file_ref: file_ref,
                lower_id: lower_id.clone(),
                fd: Arc::new(Mutex::new(path_fd)),
            })
        }).clone()
    }
}

impl View {
    fn consume_action(&self, action: Action) {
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

    let global_ctx = Arc::new(GlobalContext::new(lower_id.clone(), lower_fd));
    let action_processor = MyActionProcessor::new(global_ctx.clone());

    let root_file = global_ctx.root_file.clone();

    let am_action_processor = Arc::new(Mutex::new(action_processor));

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
            root_file.clone(),
            test_view.clone(),
            global_ctx.clone(),
            am_action_processor.clone(),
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