//! A thread kept for reads the window repeats, such as a page looking at its files every few
//! seconds. Under some OpenGL drivers every new thread leaks memory, so a page keeps one of these
//! rather than starting a thread for each look.
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};

type Job = Box<dyn FnOnce(Done) + Send>;

/// Started on first use. Its thread ends once this is dropped, after the job it is in, and is
/// never waited for, as a drive may never answer.
#[derive(Default)]
pub(crate) struct Background(Option<Worker>);

struct Worker {
    jobs: mpsc::Sender<Job>,
    busy: Arc<AtomicBool>,
}

/// Handed to each job. The worker is free again once the job drops it, so a job drops it once the
/// slow part is over, before telling the window, whose next frame may want the worker. What is
/// left of the job then only holds up the next one for a moment.
pub(crate) struct Done(Arc<AtomicBool>);

impl Drop for Done {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl Background {
    /// Runs `job` off this thread. Nothing waits in line: a worker still busy, perhaps on a drive
    /// that never answers, is left to finish alone and a new one takes over from it.
    pub(crate) fn run(&mut self, job: impl FnOnce(Done) + Send + 'static) {
        let worker = match self.0.take() {
            Some(worker) if !worker.busy.load(Ordering::Acquire) => worker,
            _ => Worker::start(),
        };
        worker.busy.store(true, Ordering::Release);
        // Its thread outlives a job that panics, so it is always there to take this.
        let _ = worker.jobs.send(Box::new(job));
        self.0 = Some(worker);
    }
}

impl Worker {
    fn start() -> Self {
        #[cfg(test)]
        STARTED.with(|n| n.set(n.get() + 1));
        let (jobs, waiting) = mpsc::channel::<Job>();
        let busy = Arc::new(AtomicBool::new(false));
        let done = busy.clone();
        std::thread::Builder::new()
            .name("background".into())
            .spawn(move || {
                for job in waiting {
                    let done = Done(done.clone());
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| job(done)));
                }
            })
            .expect("failed to spawn thread");
        Self { jobs, busy }
    }
}

#[cfg(test)]
thread_local!(static STARTED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) });

/// Worker threads started by this thread, which is where they are started from.
#[cfg(test)]
pub(crate) fn started_here() -> usize {
    STARTED.with(|n| n.get())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn reg_jobs_one_after_another_share_one_thread() {
        let mut background = Background::default();
        let before = started_here();
        let (said, heard) = mpsc::channel();
        for _ in 0..10 {
            let said = said.clone();
            background.run(move |done| {
                drop(done);
                let _ = said.send(std::thread::current().id());
            });
            heard.recv_timeout(Duration::from_secs(10)).unwrap();
            // The job has answered but may not have handed the worker back yet.
            while background.0.as_ref().unwrap().busy.load(Ordering::Acquire) {
                std::thread::yield_now();
            }
        }
        assert_eq!(started_here() - before, 1);
    }

    #[test]
    fn a_stuck_job_is_not_queued_behind_nor_holds_up_the_next() {
        let mut background = Background::default();
        let (release, stuck) = mpsc::channel::<()>();
        background.run(move |_done| {
            let _ = stuck.recv();
        });
        let (said, heard) = mpsc::channel();
        background.run(move |_done| {
            let _ = said.send(());
        });
        heard
            .recv_timeout(Duration::from_secs(10))
            .expect("the second job waited behind the first");
        drop(release);
    }

    #[test]
    fn a_job_that_panics_frees_the_worker_for_the_next() {
        let mut background = Background::default();
        let before = started_here();
        background.run(|_done| panic!("on purpose"));
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while background.0.as_ref().unwrap().busy.load(Ordering::Acquire) {
            assert!(std::time::Instant::now() < deadline, "a job that panicked left the worker busy");
            std::thread::yield_now();
        }
        let (said, heard) = mpsc::channel();
        background.run(move |_done| {
            let _ = said.send(());
        });
        heard.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(started_here() - before, 1);
    }
}
