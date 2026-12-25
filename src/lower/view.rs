use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::sync::Arc;
use std::sync::Mutex;

use crate::action::Action;
use crate::action::ActionProcessor;
use crate::analysis::action_processor::MyActionProcessor;
use crate::lower::context::LowerContext;
use crate::lower::file_handler::FileHandler;
use crate::lower::file_types::passthrough_file::PassthroughFile;
use crate::lower::inode_mapping::InodeMapping;
use crate::basic_types::LowerInodeId;
use crate::lower::inode_mapping::PassthroughMapping;
use crate::lower::open_files::OpenFiles;

pub type ViewId = String;

pub type ViewMapper = InodeMapping<Arc<dyn FileHandler>>;

pub struct View {
    id: ViewId,

    // We keep track of the access handles for each lower inode ID,
    // since we only want to maintain one access handle per lower
    // inode ID.
    access_handles: Mutex<HashMap<LowerInodeId, Arc<PassthroughFile>>>,

    lower_ctx: Arc<LowerContext>,
    inode_mapping: Arc<ViewMapper>,

    action_processor: Arc<Mutex<MyActionProcessor>>,
    pub open_files: Arc<Mutex<OpenFiles>>
}

impl View {
    pub fn new(
        id: ViewId,
        lower_ctx: Arc<LowerContext>,
        inode_mapping: Arc<ViewMapper>,
        action_processor: Arc<Mutex<MyActionProcessor>>,
        open_files: Arc<Mutex<OpenFiles>>
    ) -> Self {
        Self {
            id: id,
            access_handles: Mutex::new(HashMap::new()),
            lower_ctx: lower_ctx,
            inode_mapping: inode_mapping,
            action_processor: action_processor,
            open_files: open_files,
        }
    }

    pub fn ensure_child_handler(
        self: &Arc<Self>,
        path_fd: OwnedFd,
        lower_id: &LowerInodeId
    ) -> Arc<PassthroughFile> {

        let mut view_access_handles_lock
             = self.access_handles.lock().unwrap();

        if let Some(child)
            = view_access_handles_lock.get(&lower_id) {
            return child.clone();
        }

        let file = self.lower_ctx.get_file_data(
            lower_id.clone(),
            path_fd
        );

        let ino = self.inode_mapping.new_ino();

        let access_handle = Arc::new(
            PassthroughFile::new(
                ino,
                file,
                self.clone(),
            )
        );

        // two ways to access the access_handle, so we insert them into these hashmaps
        self.inode_mapping.insert_access_handle(access_handle.clone(), ino);

        view_access_handles_lock.insert(lower_id.clone(), access_handle.clone());
        access_handle
    }

    pub fn process_action(&self, action: Action) {
        self.action_processor.process(
            self.id.clone(),
            action
        );
    }
}