use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;

use crate::lower::file_handler::FileHandler;
use crate::lower::file_types::passthrough_file::PassthroughFile;
use crate::lower::inode_mapping::InodeMapping;
use crate::basic_types::LowerInodeId;

pub type ViewId = String;

pub type ViewMapper = InodeMapping<Arc<dyn FileHandler>>;

pub struct View {
    pub id: ViewId,

    // We keep track of the access handles for each lower inode ID,
    // since we only want to maintain one access handle per lower
    // inode ID.
    pub access_handles: Mutex<HashMap<LowerInodeId, Arc<PassthroughFile>>>
}
