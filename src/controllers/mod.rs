pub mod audio;
pub mod crop;
pub mod encoding;
pub mod files;
pub mod scale;
pub mod snip;
pub mod subtitles;
pub mod video;

/// Keep edits for this folder, including tracks temporarily absent from the batch.
pub(crate) struct TrackHistory<T, S> {
    active: Vec<T>,
    unavailable: Vec<(T, S)>,
}

impl<T, S> Default for TrackHistory<T, S> {
    fn default() -> Self {
        Self {
            active: Vec::new(),
            unavailable: Vec::new(),
        }
    }
}

impl<T: Clone, S: Default> TrackHistory<T, S> {
    fn reconcile(&mut self, settings: &mut Vec<S>, tracks: &[T], matches: impl Fn(&T, &T) -> bool) {
        let mut previous: Vec<_> = self.active.drain(..).zip(settings.drain(..)).collect();
        previous.append(&mut self.unavailable);
        // Consume duplicate identities in source order, just as encoding does.
        for track in tracks {
            let value = previous
                .iter()
                .position(|(old, _)| matches(old, track))
                .map(|index| previous.remove(index).1)
                .unwrap_or_default();
            settings.push(value);
        }
        self.active.extend_from_slice(tracks);
        self.unavailable = previous;
    }
}

#[cfg(test)]
mod tests {
    use super::TrackHistory;

    #[test]
    fn restores_reordered_and_temporarily_missing_duplicate_tracks() {
        let mut history = TrackHistory::default();
        let mut choices = Vec::new();
        history.reconcile(&mut choices, &["en", "en", "fr"], PartialEq::eq);
        choices.copy_from_slice(&[1, 2, 3]);
        history.reconcile(&mut choices, &["fr", "en", "ja"], PartialEq::eq);
        assert_eq!(choices, [3, 1, 0]);
        assert_eq!(history.unavailable, [("en", 2)]);
        history.reconcile(&mut choices, &[], PartialEq::eq);
        history.reconcile(&mut choices, &["en", "fr", "en"], PartialEq::eq);
        assert_eq!(choices, [1, 3, 2]);
    }
}
