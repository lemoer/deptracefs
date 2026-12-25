use std::sync::Arc;
use std::sync::Mutex;
use std::collections::HashMap;
use std::time::UNIX_EPOCH;

use fuser::INodeNo;
use fuser::FileAttr;
use fuser::FileType;
use nix::fcntl::OFlag;
use nix::sys::stat::Mode;

use crate::lower::fs::DepTraceFS;
use crate::lower::inode_mapping::InodeMapping;

use crate::analysis::action_processor::MyActionProcessor;
use crate::basic_types::LowerInodeId;
use crate::lower::context::LowerContext;
use crate::lower::file_handler::FileHandler;
use crate::lower::file_types::static_dir::{StaticDir, DirEntry};
use crate::lower::file_types::passthrough_file::PassthroughFile;
use crate::lower::inode_mapping::PassthroughMapping;
use crate::lower::open_files::OpenFiles;
use crate::lower::view::View;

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


pub fn init_fs(
    path: &str,
    names: Vec<&str>,
    n_threads: usize,
    allow_foreign_access: bool
) -> DepTraceFS<Arc<InodeMapping<Arc<dyn FileHandler + 'static>>>> {
    let inode_mapping: InodeMapping<Arc<dyn FileHandler>> = InodeMapping::new();

    let am_mapping
        = Arc::new(inode_mapping);

    // Open dir fd
    let lower_path = std::path::Path::new(path);
    let lower_fd = nix::fcntl::open(
        lower_path,
        OFlag::O_PATH | OFlag::O_CLOEXEC,
        Mode::empty()
    ).unwrap();
    let stat = nix::sys::stat::fstat(&lower_fd)
        .expect(&format!("Could not stat lower path {}", path));
    let lower_id = LowerInodeId::from_stat_result(&stat);

    let action_processor
        = MyActionProcessor::new(lower_id.clone());

    let lower_ctx
        = Arc::new(
            LowerContext::new(lower_id.clone(), lower_fd));

    let root_file = lower_ctx.get_root();

    let am_action_processor
        = Arc::new(Mutex::new(action_processor));

    let open_files
        = Arc::new(Mutex::new(OpenFiles::new()));

    let mut root_entries
        = HashMap::<String, DirEntry>::new();

    for id in names {

        // Inode mapping for the root directory of the lower filesystem
        let main_ino = am_mapping.new_ino();

        let test_view = Arc::new(
            View {
                id: id.to_string(),
                access_handles: Mutex::new(HashMap::new()),
                lower_ctx: lower_ctx.clone(),
                inode_mapping: am_mapping.clone(),
                action_processor: am_action_processor.clone(),
                open_files: open_files.clone(),
            }
        );

        let access_handle = PassthroughFile::new(
            main_ino,
            root_file.clone(),
            test_view.clone(),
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

    let fs = DepTraceFS::new(
        n_threads,
        am_mapping,
        allow_foreign_access,
        open_files,
    );
    fs
}