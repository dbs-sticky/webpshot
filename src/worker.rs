use crate::clipboard::{
    self, DecodeClipboardOutcome, RawClipboardPayload, build_hdrop_payload, decode_snapshot_payload,
};
use crate::util::{prune_staging_dir, unique_webp_path};
use crate::webp_enc::{ImageData, encode_best_webp};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobSource {
    ScreenCapture,
    ClipboardManual,
    ClipboardAuto,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct JobId(pub u64);

/// Owns a staged temporary `.webp` file and deletes it on drop unless explicitly marked published.
/// Guarantees zero orphaned files when jobs are superseded, stale, failed, or abandoned at shutdown.
#[derive(Debug)]
pub struct StagedFile {
    path: PathBuf,
    published: bool,
}

impl StagedFile {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            published: false,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn mark_published(&mut self) {
        self.published = true;
    }
}

impl Drop for StagedFile {
    fn drop(&mut self) {
        if !self.published {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Shared lock-free freshness gate checked by both UI thread and background worker.
#[derive(Debug)]
pub struct FreshnessGate {
    next_id: AtomicU64,
    latest_eligible_id: AtomicU64,
    auto_generation: AtomicU64,
}

impl FreshnessGate {
    pub fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            latest_eligible_id: AtomicU64::new(0),
            auto_generation: AtomicU64::new(1),
        }
    }

    /// Issue a new monotonically increasing job ID and mark it as the newest eligible job.
    pub fn accept_job(&self) -> (JobId, u64) {
        let id = self.next_id.fetch_add(1, Ordering::AcqRel);
        self.latest_eligible_id.store(id, Ordering::Release);
        (JobId(id), self.auto_generation.load(Ordering::Acquire))
    }

    /// Invalidate all outstanding automatic clipboard jobs (called when auto-convert is turned off).
    pub fn invalidate_auto_jobs(&self) {
        self.auto_generation.fetch_add(1, Ordering::AcqRel);
    }

    /// Check whether a job is still eligible to proceed (without checking clipboard sequence yet).
    pub fn is_job_eligible(&self, id: JobId, source: JobSource, auto_gen: u64) -> bool {
        if self.latest_eligible_id.load(Ordering::Acquire) != id.0 {
            return false;
        }
        if source == JobSource::ClipboardAuto
            && self.auto_generation.load(Ordering::Acquire) != auto_gen
        {
            return false;
        }
        true
    }

    /// Full freshness check combining job eligibility and current clipboard sequence number.
    pub fn is_fresh(
        &self,
        id: JobId,
        source: JobSource,
        auto_gen: u64,
        expected_seq: u32,
        current_seq: u32,
    ) -> bool {
        self.is_job_eligible(id, source, auto_gen) && current_seq == expected_seq
    }
}

#[derive(Debug)]
pub enum JobInput {
    Image(ImageData),
    ClipboardRaw {
        payload: RawClipboardPayload,
        stage: u8,
    },
}

#[derive(Debug)]
pub struct JobRequest {
    pub id: JobId,
    pub source: JobSource,
    pub auto_gen: u64,
    pub expected_seq: u32,
    pub input: JobInput,
    pub lossy_quality: u8,
    pub webp_effort: u8,
    pub preview: bool,
    pub staging_dir: PathBuf,
    pub keep_count: usize,
}

#[derive(Debug)]
pub struct ReadyToPublish {
    pub id: JobId,
    pub source: JobSource,
    pub auto_gen: u64,
    pub expected_seq: u32,
    pub staged_file: StagedFile,
    pub hdrop_payload: Vec<u8>,
    pub byte_len: usize,
    pub used_lossless: bool,
}

#[derive(Debug)]
pub enum JobOutcome {
    Ready(ReadyToPublish),
    ReadyForPreview {
        id: JobId,
        source: JobSource,
        auto_gen: u64,
        expected_seq: u32,
        image: ImageData,
    },
    NeedsClipboardFallback {
        id: JobId,
        source: JobSource,
        auto_gen: u64,
        expected_seq: u32,
        next_stage: u8,
        prior_error: String,
    },
    Empty {
        id: JobId,
        source: JobSource,
        auto_gen: u64,
    },
    Stale,
    Error {
        id: JobId,
        source: JobSource,
        auto_gen: u64,
        message: String,
    },
}

impl JobOutcome {
    fn is_auto(&self) -> bool {
        matches!(
            self,
            JobOutcome::Ready(ReadyToPublish {
                source: JobSource::ClipboardAuto,
                ..
            }) | JobOutcome::ReadyForPreview {
                source: JobSource::ClipboardAuto,
                ..
            } | JobOutcome::NeedsClipboardFallback {
                source: JobSource::ClipboardAuto,
                ..
            } | JobOutcome::Empty {
                source: JobSource::ClipboardAuto,
                ..
            } | JobOutcome::Error {
                source: JobSource::ClipboardAuto,
                ..
            }
        )
    }
}

struct QueueInner {
    pending: Option<JobRequest>,
    completed: Option<JobOutcome>,
    shutdown: bool,
}

/// Single sleeping background worker with bounded concurrency:
/// - at most 1 active job
/// - at most 1 replaceable pending slot (superseding drops older buffers immediately)
/// - at most 1 bounded completed slot (superseding drops older results & deletes unpublished files)
pub struct JobWorker {
    gate: Arc<FreshnessGate>,
    state: Arc<(Mutex<QueueInner>, Condvar)>,
    thread: Option<JoinHandle<()>>,
}

impl JobWorker {
    pub fn spawn(gate: Arc<FreshnessGate>, notify_ui: impl Fn() + Send + 'static) -> Self {
        Self::spawn_with_processor(gate, notify_ui, process_job_default)
    }

    pub fn spawn_with_processor<N, P>(gate: Arc<FreshnessGate>, notify_ui: N, processor: P) -> Self
    where
        N: Fn() + Send + 'static,
        P: Fn(JobRequest, &FreshnessGate) -> JobOutcome + Send + 'static,
    {
        let state = Arc::new((
            Mutex::new(QueueInner {
                pending: None,
                completed: None,
                shutdown: false,
            }),
            Condvar::new(),
        ));

        let worker_state = Arc::clone(&state);
        let worker_gate = Arc::clone(&gate);

        let handle = thread::Builder::new()
            .name("webpshot-worker".to_string())
            .spawn(move || {
                let (lock, cv) = &*worker_state;
                loop {
                    let job = {
                        let mut guard = lock.lock().expect("worker mutex poisoned");
                        while guard.pending.is_none() && !guard.shutdown {
                            guard = cv.wait(guard).expect("worker condvar poisoned");
                        }
                        if guard.shutdown {
                            break;
                        }
                        guard.pending.take()
                    };

                    let Some(req) = job else {
                        continue;
                    };

                    if !worker_gate.is_job_eligible(req.id, req.source, req.auto_gen) {
                        drop(req);
                        continue;
                    }

                    let outcome = processor(req, &worker_gate);

                    let should_notify = {
                        let mut guard = lock.lock().expect("worker mutex poisoned");
                        if guard.shutdown || matches!(outcome, JobOutcome::Stale) {
                            drop(outcome);
                            false
                        } else {
                            // Dropping any prior unconsumed completed job cleans up its unpublished file
                            guard.completed = Some(outcome);
                            true
                        }
                    };

                    if should_notify {
                        notify_ui();
                    }
                }
            })
            .expect("failed to spawn worker thread");

        Self {
            gate,
            state,
            thread: Some(handle),
        }
    }

    /// Submit a job non-blockingly. Replaces any waiting pending job (releasing its buffers).
    /// Returns `false` if the worker is already shutting down.
    pub fn submit(&self, req: JobRequest) -> bool {
        let (lock, cv) = &*self.state;
        let mut guard = lock.lock().expect("worker mutex poisoned");
        if guard.shutdown {
            return false;
        }
        // Replacing pending drops any older queued buffers immediately
        guard.pending = Some(req);
        cv.notify_one();
        true
    }

    /// Discard any queued automatic work immediately when auto-convert is disabled.
    pub fn drop_pending_auto_jobs(&self) {
        let (lock, _) = &*self.state;
        let mut guard = lock.lock().expect("worker mutex poisoned");
        if let Some(ref req) = guard.pending
            && req.source == JobSource::ClipboardAuto
        {
            guard.pending = None;
        }
        if guard.completed.as_ref().is_some_and(JobOutcome::is_auto) {
            guard.completed = None;
        }
    }

    /// Take the latest completed job result waiting for the UI thread (if any).
    pub fn take_completed(&self) -> Option<JobOutcome> {
        let (lock, _) = &*self.state;
        let mut guard = lock.lock().expect("worker mutex poisoned");
        guard.completed.take()
    }

    pub fn gate(&self) -> &FreshnessGate {
        &self.gate
    }

    /// Stop accepting work, discard pending/completed results (cleaning unpublished temp files),
    /// and join the worker thread so late results can never reach a destroyed window.
    pub fn shutdown(&mut self) {
        {
            let (lock, cv) = &*self.state;
            let mut guard = lock.lock().expect("worker mutex poisoned");
            guard.shutdown = true;
            guard.pending = None;
            guard.completed = None;
            cv.notify_all();
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for JobWorker {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Stage encoded WebP bytes into `staging_dir`, prune older files, and build the `CF_HDROP` payload.
pub fn stage_encoded_webp(
    bytes: &[u8],
    staging_dir: &Path,
    keep_count: usize,
) -> Result<(StagedFile, Vec<u8>), String> {
    if let Err(e) = fs::create_dir_all(staging_dir) {
        return Err(format!("Could not create temp staging folder: {e}"));
    }

    let path = unique_webp_path(staging_dir);
    if let Err(e) = fs::write(&path, bytes) {
        return Err(format!("Could not save temp WebP: {e}"));
    }

    let staged_file = StagedFile::new(path);
    prune_staging_dir(staging_dir, keep_count, Some(staged_file.path()));
    let hdrop_payload = build_hdrop_payload(staged_file.path());
    Ok((staged_file, hdrop_payload))
}

fn process_job_default(req: JobRequest, gate: &FreshnessGate) -> JobOutcome {
    let JobRequest {
        id,
        source,
        auto_gen,
        expected_seq,
        input,
        lossy_quality,
        webp_effort,
        preview,
        staging_dir,
        keep_count,
    } = req;

    if !gate.is_fresh(
        id,
        source,
        auto_gen,
        expected_seq,
        clipboard::sequence_number(),
    ) {
        return JobOutcome::Stale;
    }

    let img = match input {
        JobInput::Image(img) => img,
        JobInput::ClipboardRaw { payload, stage } => {
            match decode_snapshot_payload(payload, stage) {
                DecodeClipboardOutcome::Image(img) => img,
                DecodeClipboardOutcome::Empty => {
                    return JobOutcome::Empty {
                        id,
                        source,
                        auto_gen,
                    };
                }
                DecodeClipboardOutcome::NeedsFallback {
                    next_stage,
                    prior_error,
                } => {
                    return JobOutcome::NeedsClipboardFallback {
                        id,
                        source,
                        auto_gen,
                        expected_seq,
                        next_stage,
                        prior_error,
                    };
                }
                DecodeClipboardOutcome::Error(message) => {
                    return JobOutcome::Error {
                        id,
                        source,
                        auto_gen,
                        message,
                    };
                }
            }
        }
    };

    // Abort before expensive WebP encoding (or preview handoff) if superseded or clipboard changed.
    if !gate.is_fresh(
        id,
        source,
        auto_gen,
        expected_seq,
        clipboard::sequence_number(),
    ) {
        return JobOutcome::Stale;
    }

    if preview {
        return JobOutcome::ReadyForPreview {
            id,
            source,
            auto_gen,
            expected_seq,
            image: img,
        };
    }

    let encoded = match encode_best_webp(&img, lossy_quality, webp_effort) {
        Ok(enc) => enc,
        Err(message) => {
            return JobOutcome::Error {
                id,
                source,
                auto_gen,
                message,
            };
        }
    };
    // Release decoded pixels immediately before staging I/O
    drop(img);

    if !gate.is_fresh(
        id,
        source,
        auto_gen,
        expected_seq,
        clipboard::sequence_number(),
    ) {
        return JobOutcome::Stale;
    }

    let (staged_file, hdrop_payload) = match stage_encoded_webp(&encoded.bytes, &staging_dir, keep_count) {
        Ok(pair) => pair,
        Err(message) => {
            return JobOutcome::Error {
                id,
                source,
                auto_gen,
                message,
            };
        }
    };

    if !gate.is_job_eligible(id, source, auto_gen) {
        // `staged_file` drops here and deletes the unpublished file
        return JobOutcome::Stale;
    }

    let byte_len = encoded.bytes.len();
    let used_lossless = encoded.used_lossless;

    JobOutcome::Ready(ReadyToPublish {
        id,
        source,
        auto_gen,
        expected_seq,
        staged_file,
        hdrop_payload,
        byte_len,
        used_lossless,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::webp_enc::Pixels;
    use std::sync::atomic::AtomicUsize;

    fn dummy_img() -> ImageData {
        ImageData {
            width: 2,
            height: 2,
            pixels: Pixels::Rgb(vec![128; 12]),
        }
    }

    fn make_req(
        gate: &FreshnessGate,
        source: JobSource,
        expected_seq: u32,
        dir: &Path,
    ) -> JobRequest {
        let (id, auto_gen) = gate.accept_job();
        JobRequest {
            id,
            source,
            auto_gen,
            expected_seq,
            input: JobInput::Image(dummy_img()),
            lossy_quality: 90,
            webp_effort: 1,
            preview: false,
            staging_dir: dir.to_path_buf(),
            keep_count: 20,
        }
    }

    #[test]
    fn preview_job_returns_ready_for_preview_without_staging() {
        let dir = std::env::temp_dir().join(format!("webpshot_preview_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let gate = FreshnessGate::new();
        let mut req = make_req(
            &gate,
            JobSource::ClipboardManual,
            clipboard::sequence_number(),
            &dir,
        );
        req.preview = true;
        let out = process_job_default(req, &gate);
        assert!(matches!(out, JobOutcome::ReadyForPreview { .. }));
        assert!(
            fs::read_dir(&dir).unwrap().next().is_none(),
            "preview job must not write any temp files"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn r1_freshness_rejects_stale_sequence_superseded_id_and_disabled_auto() {
        let gate = FreshnessGate::new();

        // Job A accepted at clipboard seq 10
        let (id_a, gen_a) = gate.accept_job();
        assert!(gate.is_fresh(id_a, JobSource::ClipboardManual, gen_a, 10, 10));

        // User copies a URL -> clipboard seq advances to 11 -> A is stale!
        assert!(!gate.is_fresh(id_a, JobSource::ClipboardManual, gen_a, 10, 11));

        // Job B accepted -> A is superseded even if seq were 10
        let (id_b, gen_b) = gate.accept_job();
        assert!(!gate.is_fresh(id_a, JobSource::ClipboardManual, gen_a, 10, 10));
        assert!(gate.is_fresh(id_b, JobSource::ScreenCapture, gen_b, 11, 11));

        // Auto job accepted, then auto-convert disabled mid-job -> auto job invalidated, manual still works
        let (id_auto, gen_auto) = gate.accept_job();
        assert!(gate.is_fresh(id_auto, JobSource::ClipboardAuto, gen_auto, 12, 12));
        gate.invalidate_auto_jobs();
        assert!(!gate.is_fresh(id_auto, JobSource::ClipboardAuto, gen_auto, 12, 12));

        let (id_manual, gen_manual) = gate.accept_job();
        assert!(gate.is_fresh(id_manual, JobSource::ClipboardManual, gen_manual, 12, 12));
    }

    #[test]
    fn r1_staged_file_auto_deletes_when_unpublished() {
        let dir = std::env::temp_dir().join(format!("webpshot_stage_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let p_drop = dir.join("unpublished.webp");
        fs::write(&p_drop, b"temp").unwrap();
        {
            let _sf = StagedFile::new(p_drop.clone());
        }
        assert!(
            !p_drop.exists(),
            "unpublished staged file must be removed on drop"
        );

        let p_keep = dir.join("published.webp");
        fs::write(&p_keep, b"temp").unwrap();
        {
            let mut sf = StagedFile::new(p_keep.clone());
            sf.mark_published();
        }
        assert!(p_keep.exists(), "published staged file must remain");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn r3_bounded_burst_of_20_requests_keeps_only_newest() {
        let dir = std::env::temp_dir().join(format!("webpshot_burst_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let gate = Arc::new(FreshnessGate::new());
        let entered_first = Arc::new((Mutex::new(false), Condvar::new()));
        let release_first = Arc::new((Mutex::new(false), Condvar::new()));
        let processed_count = Arc::new(AtomicUsize::new(0));
        let done_notify = Arc::new((Mutex::new(0usize), Condvar::new()));

        let ef = Arc::clone(&entered_first);
        let rf = Arc::clone(&release_first);
        let pc = Arc::clone(&processed_count);
        let dn = Arc::clone(&done_notify);

        let mut worker = JobWorker::spawn_with_processor(
            Arc::clone(&gate),
            move || {
                let (l, cv) = &*dn;
                *l.lock().unwrap() += 1;
                cv.notify_all();
            },
            move |req, g| {
                let n = pc.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    // Signal test we are actively running job #1, then wait until released
                    {
                        let (l, cv) = &*ef;
                        *l.lock().unwrap() = true;
                        cv.notify_all();
                    }
                    let (l, cv) = &*rf;
                    let mut guard = l.lock().unwrap();
                    while !*guard {
                        guard = cv.wait(guard).unwrap();
                    }
                }
                if !g.is_job_eligible(req.id, req.source, req.auto_gen) {
                    return JobOutcome::Stale;
                }
                let p = unique_webp_path(&req.staging_dir);
                fs::write(&p, b"RIFF....WEBP").unwrap();
                JobOutcome::Ready(ReadyToPublish {
                    id: req.id,
                    source: req.source,
                    auto_gen: req.auto_gen,
                    expected_seq: req.expected_seq,
                    hdrop_payload: build_hdrop_payload(&p),
                    staged_file: StagedFile::new(p),
                    byte_len: 12,
                    used_lossless: true,
                })
            },
        );

        // Submit job 1 and wait until worker is actively processing it
        let req1 = make_req(&gate, JobSource::ClipboardManual, 1, &dir);
        assert!(worker.submit(req1));
        {
            let (l, cv) = &*entered_first;
            let mut g = l.lock().unwrap();
            while !*g {
                g = cv.wait(g).unwrap();
            }
        }

        // Submit a burst of 20 more requests while job 1 is blocked -> only the 20th pending survives
        let mut last_id = JobId(0);
        for i in 2..=21u32 {
            let req = make_req(&gate, JobSource::ClipboardManual, i, &dir);
            last_id = req.id;
            assert!(worker.submit(req));
        }

        // Release job 1
        {
            let (l, cv) = &*release_first;
            *l.lock().unwrap() = true;
            cv.notify_all();
        }

        // Wait until completion notification arrives for the final job
        {
            let (l, cv) = &*done_notify;
            let mut g = l.lock().unwrap();
            while *g == 0 {
                g = cv.wait(g).unwrap();
            }
        }

        let outcome = worker.take_completed().expect("completed job");
        match outcome {
            JobOutcome::Ready(mut ready) => {
                assert_eq!(ready.id, last_id);
                assert_eq!(ready.expected_seq, 21);
                ready.staged_file.mark_published();
            }
            other => panic!("expected Ready for last job, got {other:?}"),
        }

        // Only 2 jobs ever ran (job #1 + final job #21); all 19 intermediate ones were dropped
        assert_eq!(processed_count.load(Ordering::SeqCst), 2);

        worker.shutdown();
        // Post-shutdown submit is rejected cleanly
        let late = make_req(&gate, JobSource::ClipboardManual, 99, &dir);
        assert!(!worker.submit(late));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn r3_shutdown_during_active_conversion_cleans_unpublished_file() {
        let dir = std::env::temp_dir().join(format!("webpshot_shut_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let gate = Arc::new(FreshnessGate::new());
        let entered = Arc::new((Mutex::new(false), Condvar::new()));
        let release = Arc::new((Mutex::new(false), Condvar::new()));
        let staged_path_slot = Arc::new(Mutex::new(None::<PathBuf>));

        let e2 = Arc::clone(&entered);
        let r2 = Arc::clone(&release);
        let sp = Arc::clone(&staged_path_slot);

        let mut worker = JobWorker::spawn_with_processor(
            Arc::clone(&gate),
            || {},
            move |req, _| {
                let p = unique_webp_path(&req.staging_dir);
                fs::write(&p, b"RIFF....WEBP").unwrap();
                *sp.lock().unwrap() = Some(p.clone());
                {
                    let (l, cv) = &*e2;
                    *l.lock().unwrap() = true;
                    cv.notify_all();
                }
                let (l, cv) = &*r2;
                let mut g = l.lock().unwrap();
                while !*g {
                    g = cv.wait(g).unwrap();
                }
                JobOutcome::Ready(ReadyToPublish {
                    id: req.id,
                    source: req.source,
                    auto_gen: req.auto_gen,
                    expected_seq: req.expected_seq,
                    hdrop_payload: build_hdrop_payload(&p),
                    staged_file: StagedFile::new(p),
                    byte_len: 12,
                    used_lossless: true,
                })
            },
        );

        let req = make_req(&gate, JobSource::ScreenCapture, 5, &dir);
        assert!(worker.submit(req));
        {
            let (l, cv) = &*entered;
            let mut g = l.lock().unwrap();
            while !*g {
                g = cv.wait(g).unwrap();
            }
        }

        // Release worker right as shutdown runs
        {
            let (l, cv) = &*release;
            *l.lock().unwrap() = true;
            cv.notify_all();
        }
        worker.shutdown();

        assert!(worker.take_completed().is_none());
        let created = staged_path_slot.lock().unwrap().clone().unwrap();
        assert!(
            !created.exists(),
            "shutdown must clean up unpublished temp file"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn drop_pending_auto_jobs_clears_all_auto_outcome_variants() {
        let gate = Arc::new(FreshnessGate::new());
        let done = Arc::new((Mutex::new(false), Condvar::new()));
        let d2 = Arc::clone(&done);
        let dir = std::env::temp_dir();

        let mut worker = JobWorker::spawn_with_processor(
            Arc::clone(&gate),
            move || {
                let (l, cv) = &*d2;
                *l.lock().unwrap() = true;
                cv.notify_all();
            },
            |req, _| JobOutcome::NeedsClipboardFallback {
                id: req.id,
                source: req.source,
                auto_gen: req.auto_gen,
                expected_seq: req.expected_seq,
                next_stage: 1,
                prior_error: "bad png".to_string(),
            },
        );

        let req = make_req(&gate, JobSource::ClipboardAuto, 7, &dir);
        assert!(worker.submit(req));
        {
            let (l, cv) = &*done;
            let mut g = l.lock().unwrap();
            while !*g {
                g = cv.wait(g).unwrap();
            }
        }

        worker.drop_pending_auto_jobs();
        assert!(worker.take_completed().is_none());
        worker.shutdown();
    }
}
