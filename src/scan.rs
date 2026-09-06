//! Shared lifecycle for cancellable background inspections.
use crate::{model::VideoFile, process::CancellationToken};
use std::sync::mpsc::{self, Receiver, TryRecvError};

#[derive(Debug, Default)]
pub enum ScanState<R> {
    #[default]
    Idle,
    Scanning {
        scanned: usize,
        total: usize,
    },
    Complete(R),
    Failed(String),
}

enum Update<R> {
    Progress(usize),
    Complete(R),
}

pub struct ScanWorker<R> {
    receiver: Receiver<Update<R>>,
    cancel: CancellationToken,
    total: usize,
}

impl<R: Send + 'static> ScanWorker<R> {
    pub fn task(work: impl FnOnce(&CancellationToken) -> R + Send + 'static) -> Self {
        let cancel = CancellationToken::default();
        let worker_cancel = cancel.clone();
        let (sender, receiver) = mpsc::sync_channel(1);
        std::thread::spawn(move || {
            if worker_cancel.is_cancelled() {
                return;
            }
            let result = work(&worker_cancel);
            if !worker_cancel.is_cancelled() {
                let _ = sender.send(Update::Complete(result));
            }
        });
        Self {
            receiver,
            cancel,
            total: 0,
        }
    }
    pub fn start<T: Send + 'static>(
        files: &[VideoFile],
        inspect: impl Fn(&VideoFile, &CancellationToken) -> T + Send + 'static,
        summarize: impl FnOnce(Vec<T>) -> R + Send + 'static,
    ) -> Self {
        let files: Vec<_> = files
            .iter()
            .filter(|file| file.selected_for_batch)
            .cloned()
            .collect();
        let total = files.len();
        let cancel = CancellationToken::default();
        let worker_cancel = cancel.clone();
        // Progress is coalesced; large folders cannot accumulate an unbounded queue.
        let (sender, receiver) = mpsc::sync_channel(1);
        std::thread::spawn(move || {
            let mut results = Vec::with_capacity(total);
            for (index, file) in files.iter().enumerate() {
                if worker_cancel.is_cancelled() {
                    return;
                }
                results.push(inspect(file, &worker_cancel));
                if worker_cancel.is_cancelled() {
                    return;
                }
                let _ = sender.try_send(Update::Progress(index + 1));
            }
            if !worker_cancel.is_cancelled() {
                let _ = sender.send(Update::Complete(summarize(results)));
            }
        });
        Self {
            receiver,
            cancel,
            total,
        }
    }

    pub fn initial_state(&self) -> ScanState<R> {
        ScanState::Scanning {
            scanned: 0,
            total: self.total,
        }
    }

    /// Returns true on completion or failure; dropping a replaced worker cancels it.
    pub fn poll(worker: &mut Option<Self>, state: &mut ScanState<R>) -> bool {
        let Some(active) = worker.as_ref() else {
            return false;
        };
        loop {
            match active.receiver.try_recv() {
                Ok(Update::Progress(scanned)) => {
                    *state = ScanState::Scanning {
                        scanned,
                        total: active.total,
                    }
                }
                Ok(Update::Complete(result)) => {
                    *state = ScanState::Complete(result);
                    break;
                }
                Err(TryRecvError::Empty) => return false,
                Err(TryRecvError::Disconnected) => {
                    *state =
                        ScanState::Failed("The inspection worker ended unexpectedly.".to_owned());
                    break;
                }
            }
        }
        *worker = None;
        true
    }
}

impl<R> Drop for ScanWorker<R> {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};
    fn await_done<R: Send + 'static>(worker: &mut Option<ScanWorker<R>>, state: &mut ScanState<R>) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while !ScanWorker::poll(worker, state) {
            assert!(Instant::now() < deadline, "worker did not complete");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    #[test]
    fn replaced_worker_cancels_and_cannot_apply_stale_results() {
        let (started, ready) = mpsc::channel();
        let (stopped, cancelled) = mpsc::channel();
        let mut worker = Some(ScanWorker::task(move |cancel| {
            started.send(()).unwrap();
            let deadline = Instant::now() + Duration::from_secs(3);
            while !cancel.is_cancelled() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            stopped.send(cancel.is_cancelled()).unwrap();
            "old folder"
        }));
        ready.recv_timeout(Duration::from_secs(3)).unwrap();
        // Replacing the only receiver also cancels the previous operation.
        assert!(worker.is_some());
        worker = Some(ScanWorker::task(|_| "new folder"));
        assert!(cancelled.recv_timeout(Duration::from_secs(3)).unwrap());
        let mut state = ScanState::Idle;
        await_done(&mut worker, &mut state);
        assert!(matches!(state, ScanState::Complete("new folder")));
        assert!(worker.is_none());
    }
    #[test]
    fn inspections_preserve_order_and_exclude_unselected_files() {
        let files: Vec<_> = (0..3)
            .map(|index| VideoFile {
                name: index.to_string(),
                path: index.to_string().into(),
                size_bytes: 0,
                selected_for_batch: index != 1,
            })
            .collect();
        let mut worker = Some(ScanWorker::start(
            &files,
            |file, _| file.name.clone(),
            |results| results,
        ));
        let mut state = worker.as_ref().unwrap().initial_state();
        await_done(&mut worker, &mut state);
        assert!(matches!(state, ScanState::Complete(result) if result == ["0", "2"]));
    }
    #[test]
    fn disconnected_worker_becomes_a_visible_failure() {
        let (sender, receiver) = mpsc::channel::<Update<()>>();
        drop(sender);
        let mut worker = Some(ScanWorker {
            receiver,
            cancel: CancellationToken::default(),
            total: 0,
        });
        let mut state = ScanState::Idle;
        assert!(ScanWorker::poll(&mut worker, &mut state));
        assert!(matches!(state, ScanState::Failed(_)));
        assert!(worker.is_none());
    }
}
