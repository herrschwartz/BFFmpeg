use crate::library::{FolderListing, VIDEO_EXTENSIONS, read_video_files};
use crate::media::inspect_with_bitrates;
use crate::model::{AppModel, MediaInfo};
use crate::scan::{ScanState, ScanWorker};
use rfd::FileDialog;
use std::path::{Path, PathBuf};

#[derive(Default)]
pub struct FilesController {
    folder_scan: Option<ScanWorker<FolderListing>>,
    folder_state: ScanState<FolderListing>,
    pending_selection: Option<PathBuf>,
    media_info_receiver: Option<ScanWorker<Result<MediaInfo, String>>>,
    media_state: ScanState<Result<MediaInfo, String>>,
}

impl FilesController {
    pub fn open_folder(
        &mut self,
        model: &mut AppModel,
        folder: PathBuf,
        selection: Option<PathBuf>,
    ) {
        self.clear_inspection();
        model.set_current_folder(folder.clone());
        self.pending_selection = selection;
        let worker = ScanWorker::task(move |cancel| read_video_files(&folder, cancel));
        self.folder_state = worker.initial_state();
        self.folder_scan = Some(worker);
    }

    pub fn poll_folder(&mut self, model: &mut AppModel) -> bool {
        if !ScanWorker::poll(&mut self.folder_scan, &mut self.folder_state) {
            return false;
        }
        model.folder_loading = false;
        match std::mem::replace(&mut self.folder_state, ScanState::Idle) {
            ScanState::Complete(listing) => {
                model.video_files = listing.files;
                model.folder_scan_error = listing.error;
            }
            ScanState::Failed(error) => model.folder_scan_error = Some(error),
            _ => unreachable!("worker reports a terminal state"),
        }
        if let Some(path) = self.pending_selection.take() {
            for file in &mut model.video_files {
                file.selected_for_batch = file.path == path;
            }
            if let Some(index) = model.video_files.iter().position(|file| file.path == path) {
                self.select_video_file(model, index);
            } else {
                model.folder_scan_error = Some(format!(
                    "The selected file {} could not be loaded.",
                    path.display()
                ));
            }
        }
        true
    }

    pub fn clear_inspection(&mut self) {
        self.media_info_receiver = None;
        self.media_state = ScanState::Idle;
    }
    pub fn is_scanning(&self) -> bool {
        self.media_info_receiver.is_some() || self.folder_scan.is_some()
    }

    pub fn pick_folder(&self, current_folder: &Path) -> Option<PathBuf> {
        FileDialog::new()
            .set_directory(current_folder)
            .pick_folder()
    }

    pub fn pick_video_file(&self, current_folder: &Path) -> Option<PathBuf> {
        FileDialog::new()
            .set_directory(current_folder)
            .add_filter("Video files", VIDEO_EXTENSIONS)
            .pick_file()
    }

    pub fn select_video_file(&mut self, model: &mut AppModel, index: usize) {
        let Some(path) = model.video_files.get(index).map(|file| file.path.clone()) else {
            return;
        };

        model.selected_video_index = Some(index);
        model.selected_media_info = None;
        model.media_info_error = None;
        model.media_info_loading = true;

        let worker = ScanWorker::task(move |cancel| {
            inspect_with_bitrates(&path, cancel).map(|info| info.info.clone())
        });
        self.media_state = worker.initial_state();
        self.media_info_receiver = Some(worker);
    }

    pub fn poll_media_info(&mut self, model: &mut AppModel) {
        if !ScanWorker::poll(&mut self.media_info_receiver, &mut self.media_state) {
            return;
        }
        model.media_info_loading = false;
        match std::mem::replace(&mut self.media_state, ScanState::Idle) {
            ScanState::Complete(Ok(info)) => {
                model.selected_media_info = Some(info);
                model.media_info_error = None;
            }
            ScanState::Complete(Err(error)) | ScanState::Failed(error) => {
                model.selected_media_info = None;
                model.media_info_error = Some(error);
            }
            _ => unreachable!("worker reports a terminal state"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestDirectory, model};
    #[test]
    fn async_file_picker_selects_only_requested_file() {
        let directory = TestDirectory::new();
        let selected = directory.path().join("selected.mkv");
        std::fs::write(&selected, b"fixture").unwrap();
        std::fs::write(directory.path().join("other.mkv"), b"fixture").unwrap();
        let mut model = model();
        let mut controller = FilesController::default();
        controller.open_folder(
            &mut model,
            directory.path().to_path_buf(),
            Some(selected.clone()),
        );
        assert!(model.folder_loading);
        assert!(model.video_files.is_empty());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while !controller.poll_folder(&mut model) {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        controller.clear_inspection();
        assert!(!model.folder_loading);
        assert_eq!(model.selected_batch_file_count(), 1);
        assert_eq!(
            model.video_files[model.selected_video_index.unwrap()].path,
            selected
        );
    }
}
