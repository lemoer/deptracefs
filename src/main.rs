mod common;

use std::os::fd::OwnedFd;
use std::sync::Arc;
use std::sync::Mutex;

use std::collections::HashMap;

use clap::Parser;
use fuser::MountOption;

use crate::common::args::CommonArgs;

use crate::basic_types::LowerInodeId;
use crate::lower::file_handler::FileHandler;
use crate::lower::file_types::passthrough_file::PassthroughFile;
use crate::lower::inode_mapping::InodeMapping;

mod analysis;
mod basic_types;
mod helper;
mod lower;
mod action;

#[derive(Parser)]
#[command(version, author = "Christopher Berner")]
struct Args {
    #[clap(flatten)]
    common_args: CommonArgs,
}

type ViewId = String;

const LOWER_PATH: &str = "/tmp/lower";

type ViewMapper = InodeMapping<Arc<dyn FileHandler>>;

struct View {
    id: ViewId,

    // We keep track of the access handles for each lower inode ID,
    // since we only want to maintain one access handle per lower
    // inode ID.
    access_handles: Mutex<HashMap<LowerInodeId, Arc<PassthroughFile>>>
}

struct FileData {
    lower_id: LowerInodeId,
    fd: Arc<Mutex<OwnedFd>>,
}

fn main() {
    let args = Args::parse();
    env_logger::init();

    let mut cfg = args.common_args.config();
    cfg.mount_options
        .extend([MountOption::RW, MountOption::FSName("deptracefs".to_string())]);

    //cfg.acl = fuser::SessionACL::All;

    let fs = lower::factory::init_fs(
        LOWER_PATH,
        vec!["test", "test2"],
        args.common_args.n_threads,
        args.common_args.allow_foreign_access,
    );

    fuser::mount(fs, &args.common_args.mount_point, &cfg).unwrap();
}
