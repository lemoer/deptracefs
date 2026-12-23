use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::sync::{Arc, Mutex};
use crate::basic_types::LowerInodeId;

pub struct FileData {
    pub lower_id: LowerInodeId,
    pub fd: Arc<Mutex<OwnedFd>>,
}

pub struct LowerContext {
    // For now, we keep all FD open, so the LowerFileID is a good indicator of the file.
    // If we close the FDs, we would need a more sophisticated way to track the files,
    // since the lower file ino might be reused for different files over time, depending
    // on the lower file system.
    file_data: Mutex<HashMap<LowerInodeId, Arc<FileData>>>,
    root_file: Arc<FileData>,
}

impl LowerContext {
    pub fn new(root: LowerInodeId, root_fd: OwnedFd) -> Self {
        let root_file = Arc::new(FileData {
            lower_id: root.clone(),
            fd: Arc::new(Mutex::new(root_fd)),
        });

        Self {
            file_data: Mutex::new(HashMap::new()),
            root_file,
        }
    }

    pub fn get_root(&self) -> Arc<FileData> {
        self.root_file.clone()
    }

    pub fn get_file_data(
        &self,
        lower_id: LowerInodeId,
        path_fd: OwnedFd
    ) -> Arc<FileData> {
        let mut file_data_lock = self.file_data.lock().unwrap();

        file_data_lock.entry(lower_id.clone()).or_insert_with(|| {
            Arc::new(FileData {
                lower_id: lower_id.clone(),
                fd: Arc::new(Mutex::new(path_fd)),
            })
        }).clone()
    }
}
