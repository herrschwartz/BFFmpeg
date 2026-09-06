use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

pub struct TestDirectory(PathBuf);

impl TestDirectory {
    pub fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "bffmpeg-test-{}-{nonce}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub fn model() -> crate::model::AppModel {
    use crate::model::{AppModel, Config, OutputContainer};
    AppModel {
        config_path: PathBuf::new(),
        config: Config {
            default_profile: None,
            profiles: Default::default(),
        },
        selected_profile: String::new(),
        current_folder: PathBuf::new(),
        video_files: Vec::new(),
        folder_loading: false,
        folder_scan_error: None,
        selected_video_index: None,
        selected_media_info: None,
        media_info_error: None,
        media_info_loading: false,
        output_directory: String::new(),
        output_container: OutputContainer::Mkv,
        target_size_enabled: false,
        target_size_megabytes: 20.0,
    }
}
