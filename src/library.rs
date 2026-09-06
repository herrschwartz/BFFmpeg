use crate::{model::VideoFile, process::CancellationToken};
use std::{fs, path::Path};

pub const VIDEO_EXTENSIONS: &[&str] = &[
    "avi", "flv", "m2ts", "m4v", "mkv", "mov", "mp4", "mpeg", "mpg", "ts", "webm", "wmv",
];

pub fn is_video_file(path: &Path) -> bool {
    path.extension()
        .and_then(|value| value.to_str())
        .is_some_and(|value| {
            VIDEO_EXTENSIONS
                .iter()
                .any(|extension| extension.eq_ignore_ascii_case(value))
        })
}

#[derive(Debug, Default)]
pub struct FolderListing {
    pub files: Vec<VideoFile>,
    pub error: Option<String>,
}

pub fn read_video_files(folder: &Path, cancel: &CancellationToken) -> FolderListing {
    let mut listing = FolderListing::default();
    let entries = match fs::read_dir(folder) {
        Ok(entries) => entries,
        Err(error) => {
            listing.error = Some(format!("Could not list {}: {error}", folder.display()));
            return listing;
        }
    };
    let mut skipped = 0;
    for entry in entries {
        if cancel.is_cancelled() {
            return listing;
        }
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => {
                skipped += 1;
                continue;
            }
        };
        let path = entry.path();
        // Avoid a metadata request for every unrelated file on network storage.
        if !is_video_file(&path) {
            continue;
        }
        match entry.metadata() {
            Ok(metadata) if metadata.is_file() => listing.files.push(VideoFile {
                name: entry.file_name().to_string_lossy().into_owned(),
                path,
                size_bytes: metadata.len(),
                selected_for_batch: true,
            }),
            Ok(_) => {}
            Err(_) => skipped += 1,
        }
    }
    listing
        .files
        .sort_by_cached_key(|file| file.name.to_lowercase());
    if skipped > 0 {
        listing.error = Some(format!(
            "Could not read {skipped} folder entries; accessible videos are shown."
        ));
    }
    listing
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestDirectory;
    #[test]
    fn folder_listing_filters_and_sorts_supported_files() {
        let directory = TestDirectory::new();
        for name in ["z.MKV", "A.mp4", "notes.txt"] {
            fs::write(directory.path().join(name), b"test").unwrap();
        }
        fs::create_dir(directory.path().join("folder.mkv")).unwrap();
        let result = read_video_files(directory.path(), &CancellationToken::default());
        assert!(result.error.is_none());
        assert_eq!(
            result
                .files
                .iter()
                .map(|file| file.name.as_str())
                .collect::<Vec<_>>(),
            vec!["A.mp4", "z.MKV"]
        );
    }
}
