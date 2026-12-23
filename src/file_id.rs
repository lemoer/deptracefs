
use std::collections::HashMap;
use std::sync::Mutex;
use crate::basic_types::Path;

pub enum FileRef {
    FileID {
        first_known_path: Path,
        instance_id: u64
    },
    Root
}

impl std::fmt::Display for FileRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FileRef::FileID { first_known_path, instance_id } => {
                write!(f, "{}#{}", first_known_path, instance_id)
            }
            FileRef::Root => write!(f, "@"),
        }
    }
}

pub struct FileIDGenerator {
    first_known_paths_id: Mutex<HashMap<Path, u64>>
}

impl FileIDGenerator {
    pub fn new() -> Self {
        Self {
            first_known_paths_id: Mutex::new(HashMap::new()),
        }
    }

    pub fn generate_file_id(&self, first_known_path: Path) -> FileRef {
        let mut first_known_paths_id = self.first_known_paths_id.lock().unwrap();
        let instance_id = first_known_paths_id.entry(first_known_path.clone()).or_insert(0);
        *instance_id += 1;
        FileRef::FileID {
            first_known_path,
            instance_id: *instance_id,
        }
    }
}
