//! The backend's async runtime: one pool of threads for futures and for
//! blocking work. A task that finds no idle thread starts one, and a thread
//! that finds no task for `IDLE_THREAD_LIFE` ends, so Prism holds no worker
//! threads while nothing runs. It replaced tokio, of which Prism used only
//! this part: 4 workers that lived as long as the app, and about 0.5 MB of code.

use std::any::Any;
use std::collections::VecDeque;
use std::future::Future;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::pin::{pin, Pin};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard};
use std::task::{Context, Poll, Wake, Waker};
use std::thread::Thread;
use std::time::{Duration, Instant};

type Job = Box<dyn FnOnce() + Send>;

/// A burst (typed keys, thumbnails, a repeated open) reuses its threads.
const IDLE_THREAD_LIFE: Duration = Duration::from_secs(10);
/// Blocking work holds its thread, so the limit is high: a queue behind slow
/// shell calls must not stop a search.
const MAX_THREADS: usize = 256;

static POOL: LazyLock<Pool> = LazyLock::new(Pool::default);
static TIMER: LazyLock<Timer> = LazyLock::new(Timer::default);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

#[derive(Default)]
struct Pool {
    state: Mutex<PoolState>,
    work: Condvar,
}

#[derive(Default)]
struct PoolState {
    jobs: VecDeque<Job>,
    threads: usize,
    idle: usize,
}

impl Pool {
    fn run(&'static self, job: Job) {
        let mut state = lock(&self.state);
        state.jobs.push_back(job);
        // An idle thread takes one job. Jobs that wait for a thread that is
        // about to wake count too, or a second job would wait for the first.
        if state.jobs.len() <= state.idle || state.threads >= MAX_THREADS {
            drop(state);
            self.work.notify_one();
            return;
        }
        state.threads += 1;
        drop(state);
        let started = std::thread::Builder::new().name("prism-core".into()).spawn(|| self.work_loop());
        if let Err(error) = started {
            let mut state = lock(&self.state);
            state.threads -= 1;
            assert!(state.threads > 0, "failed to start a prism-core thread: {error}");
            // The threads that run take the job when they are free.
        }
    }

    fn work_loop(&self) {
        let mut state = lock(&self.state);
        loop {
            if let Some(job) = state.jobs.pop_front() {
                drop(state);
                // A task keeps its own panic for its handle.
                let _ = catch_unwind(AssertUnwindSafe(job));
                state = lock(&self.state);
                continue;
            }
            state.idle += 1;
            let (woken, wait) = self
                .work
                .wait_timeout_while(state, IDLE_THREAD_LIFE, |state| state.jobs.is_empty())
                .unwrap_or_else(|error| error.into_inner());
            state = woken;
            state.idle -= 1;
            if wait.timed_out() && state.jobs.is_empty() {
                state.threads -= 1;
                return;
            }
        }
    }
}

/// The panic of a task.
#[derive(Debug)]
pub struct JoinError(String);

impl JoinError {
    fn new(panic: Box<dyn Any + Send>) -> Self {
        let message = panic
            .downcast_ref::<&str>()
            .map(|text| text.to_string())
            .or_else(|| panic.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "unknown".to_string());
        Self(message)
    }
}

impl std::fmt::Display for JoinError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the task panicked: {}", self.0)
    }
}

impl std::error::Error for JoinError {}

/// How a task ended, and who waits for it. It does not know the type of the result, so the app has this code once and
/// not for each of its tasks.
#[derive(Default)]
struct TaskEnd {
    state: Mutex<TaskEndState>,
}

#[derive(Default)]
struct TaskEndState {
    end: Option<Result<(), JoinError>>,
    waiter: Option<Waker>,
}

impl TaskEnd {
    fn finish(&self, end: Result<(), JoinError>) {
        let waiter = {
            let mut state = lock(&self.state);
            state.end = Some(end);
            state.waiter.take()
        };
        if let Some(waiter) = waiter {
            waiter.wake();
        }
    }

    fn poll(&self, cx: &mut Context<'_>) -> Poll<Result<(), JoinError>> {
        let mut state = lock(&self.state);
        match state.end.take() {
            Some(end) => Poll::Ready(end),
            None => {
                state.waiter = Some(cx.waker().clone());
                Poll::Pending
            }
        }
    }
}

/// The result of a task. The task runs to its end also when nobody waits.
pub struct JoinHandle<T> {
    end: Arc<TaskEnd>,
    /// Set before `end`, unless the task panicked.
    result: Arc<Mutex<Option<T>>>,
}

impl<T> JoinHandle<T> {
    fn new() -> Self {
        Self { end: Arc::default(), result: Arc::new(Mutex::new(None)) }
    }
}

impl<T> Future for JoinHandle<T> {
    type Output = Result<T, JoinError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.end.poll(cx).map_ok(|()| lock(&self.result).take().expect("a task ends with a result or a panic"))
    }
}

type BoxedTask = Pin<Box<dyn Future<Output = ()> + Send>>;

/// A spawned future. It is in the queue, or it runs, or it waits for a wake.
struct Task {
    state: Mutex<TaskState>,
}

enum TaskState {
    Waiting(BoxedTask),
    Queued(BoxedTask),
    Running { woken: bool },
    Done,
}

impl Task {
    fn schedule(self: &Arc<Self>) {
        {
            let mut state = lock(&self.state);
            match std::mem::replace(&mut *state, TaskState::Done) {
                TaskState::Waiting(future) => *state = TaskState::Queued(future),
                TaskState::Running { .. } => {
                    *state = TaskState::Running { woken: true };
                    return;
                }
                unchanged => {
                    *state = unchanged;
                    return;
                }
            }
        }
        let task = Arc::clone(self);
        POOL.run(Box::new(move || task.poll()));
    }

    fn poll(self: Arc<Self>) {
        let mut future = {
            let mut state = lock(&self.state);
            match std::mem::replace(&mut *state, TaskState::Running { woken: false }) {
                TaskState::Queued(future) => future,
                other => {
                    *state = other;
                    return;
                }
            }
        };
        let waker = Waker::from(Arc::clone(&self));
        let pending = future.as_mut().poll(&mut Context::from_waker(&waker)).is_pending();
        let woken = {
            let mut state = lock(&self.state);
            let woken = matches!(*state, TaskState::Running { woken: true });
            *state = if pending { TaskState::Waiting(future) } else { TaskState::Done };
            pending && woken
        };
        if woken {
            self.schedule();
        }
    }
}

impl Wake for Task {
    fn wake(self: Arc<Self>) {
        self.schedule();
    }
}

/// Runs a future, and tells its end to `end`: also a panic.
struct Supervised {
    future: Option<BoxedTask>,
    end: Arc<TaskEnd>,
}

impl Future for Supervised {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let Some(future) = self.future.as_mut() else {
            return Poll::Ready(());
        };
        let end = match catch_unwind(AssertUnwindSafe(|| future.as_mut().poll(cx))) {
            Ok(Poll::Pending) => return Poll::Pending,
            Ok(Poll::Ready(())) => Ok(()),
            Err(panic) => Err(JoinError::new(panic)),
        };
        // What the future holds goes before the waiter runs.
        self.future = None;
        self.end.finish(end);
        Poll::Ready(())
    }
}

pub fn spawn<F>(future: F) -> JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    let handle = JoinHandle::new();
    let result = Arc::clone(&handle.result);
    spawn_boxed(
        Box::pin(async move {
            let value = future.await;
            *lock(&result) = Some(value);
        }),
        Arc::clone(&handle.end),
    );
    handle
}

fn spawn_boxed(future: BoxedTask, end: Arc<TaskEnd>) {
    let future = Box::pin(Supervised { future: Some(future), end });
    Arc::new(Task { state: Mutex::new(TaskState::Waiting(future)) }).schedule();
}

pub fn spawn_blocking<F, R>(work: F) -> JoinHandle<R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    let handle = JoinHandle::new();
    let result = Arc::clone(&handle.result);
    run_job(
        Box::new(move || {
            let value = work();
            *lock(&result) = Some(value);
        }),
        Arc::clone(&handle.end),
    );
    handle
}

fn run_job(job: Job, end: Arc<TaskEnd>) {
    POOL.run(Box::new(move || end.finish(catch_unwind(AssertUnwindSafe(job)).map_err(JoinError::new))));
}

struct Unpark(Thread);

impl Wake for Unpark {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
}

/// Runs a future to completion on the calling thread (never a runtime thread).
pub fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = pin!(future);
    let waker = Waker::from(Arc::new(Unpark(std::thread::current())));
    loop {
        if let Poll::Ready(value) = future.as_mut().poll(&mut Context::from_waker(&waker)) {
            return value;
        }
        std::thread::park();
    }
}

/// Wakes sleeping tasks from one pool thread, which ends when none sleeps.
#[derive(Default)]
struct Timer {
    state: Mutex<TimerState>,
    earlier: Condvar,
}

#[derive(Default)]
struct TimerState {
    sleepers: Vec<(Instant, Waker)>,
    running: bool,
}

impl Timer {
    fn add(&'static self, due: Instant, waker: Waker) {
        let mut state = lock(&self.state);
        state.sleepers.push((due, waker));
        if !std::mem::replace(&mut state.running, true) {
            POOL.run(Box::new(|| self.wake_loop()));
        }
        drop(state);
        self.earlier.notify_one();
    }

    fn wake_loop(&self) {
        let mut state = lock(&self.state);
        loop {
            let now = Instant::now();
            let (due, later) = std::mem::take(&mut state.sleepers).into_iter().partition::<Vec<_>, _>(|(due, _)| *due <= now);
            state.sleepers = later;
            if !due.is_empty() {
                drop(state);
                due.into_iter().for_each(|(_, waker)| waker.wake());
                state = lock(&self.state);
                continue;
            }
            let Some(next) = state.sleepers.iter().map(|(due, _)| *due).min() else {
                state.running = false;
                return;
            };
            state = self.earlier.wait_timeout(state, next - now).unwrap_or_else(|error| error.into_inner()).0;
        }
    }
}

/// Waits for `duration`. For delays of seconds: it is as exact as the
/// system tick (16 ms).
pub async fn sleep(duration: Duration) {
    let due = Instant::now() + duration;
    std::future::poll_fn(|cx| {
        if Instant::now() >= due {
            return Poll::Ready(());
        }
        TIMER.add(due, cx.waker().clone());
        Poll::Pending
    })
    .await;
}

/// A lock that a task may hold while it waits.
#[derive(Default)]
pub struct AsyncMutex {
    state: Mutex<(bool, VecDeque<Waker>)>,
}

pub struct AsyncGuard<'a>(&'a AsyncMutex);

impl AsyncMutex {
    pub async fn lock(&self) -> AsyncGuard<'_> {
        std::future::poll_fn(|cx| {
            let mut state = lock(&self.state);
            if std::mem::replace(&mut state.0, true) {
                state.1.push_back(cx.waker().clone());
                return Poll::Pending;
            }
            Poll::Ready(AsyncGuard(self))
        })
        .await
    }
}

impl Drop for AsyncGuard<'_> {
    fn drop(&mut self) {
        // Every waiter tries again: a waiter that was dropped must not keep
        // the wake for itself. There are only a few.
        let waiters = {
            let mut state = lock(&self.0.state);
            state.0 = false;
            std::mem::take(&mut state.1)
        };
        waiters.into_iter().for_each(Waker::wake);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn tasks_give_their_results_and_their_panics() {
        assert_eq!(block_on(spawn(async { spawn_blocking(|| 40).await.unwrap() + 2 })).unwrap(), 42);
        let error = block_on(spawn_blocking(|| -> u8 { panic!("blocking {}", 1) })).unwrap_err();
        assert_eq!(error.to_string(), "the task panicked: blocking 1");
        let error = block_on(spawn(async { panic!("future") })).unwrap_err();
        assert_eq!(error.to_string(), "the task panicked: future");
    }

    #[test]
    fn a_dropped_handle_does_not_stop_its_task() {
        let (sender, receiver) = std::sync::mpsc::channel();
        drop(spawn(async move {
            sleep(Duration::from_millis(30)).await;
            sender.send(7).unwrap();
        }));
        assert_eq!(receiver.recv_timeout(Duration::from_secs(5)), Ok(7));
    }

    #[test]
    fn blocked_threads_do_not_stop_new_work() {
        let (release, blocked) = std::sync::mpsc::channel::<()>();
        let blocked = Arc::new(Mutex::new(blocked));
        let holders: Vec<_> = (0..40)
            .map(|_| {
                let blocked = Arc::clone(&blocked);
                spawn_blocking(move || lock(&blocked).recv().is_ok())
            })
            .collect();
        assert_eq!(block_on(spawn_blocking(|| 1)).unwrap(), 1);
        (0..40).for_each(|_| release.send(()).unwrap());
        for holder in holders {
            assert!(block_on(holder).unwrap());
        }
    }

    #[test]
    fn the_lock_lets_one_task_in_at_a_time() {
        static LOCK: LazyLock<AsyncMutex> = LazyLock::new(AsyncMutex::default);
        static INSIDE: AtomicUsize = AtomicUsize::new(0);
        static RUNS: AtomicUsize = AtomicUsize::new(0);
        let tasks: Vec<_> = (0..20)
            .map(|_| {
                spawn(async {
                    let _guard = LOCK.lock().await;
                    assert_eq!(INSIDE.fetch_add(1, Ordering::SeqCst), 0);
                    spawn_blocking(|| std::thread::sleep(Duration::from_millis(1))).await.unwrap();
                    INSIDE.fetch_sub(1, Ordering::SeqCst);
                    RUNS.fetch_add(1, Ordering::SeqCst);
                })
            })
            .collect();
        for task in tasks {
            block_on(task).unwrap();
        }
        assert_eq!(RUNS.load(Ordering::SeqCst), 20);
    }

    #[test]
    fn sleepers_wake_in_the_order_of_their_time() {
        let started = Instant::now();
        let long = spawn(async move {
            sleep(Duration::from_millis(120)).await;
            started.elapsed()
        });
        let short = spawn(async move {
            sleep(Duration::from_millis(30)).await;
            started.elapsed()
        });
        let (short, long) = (block_on(short).unwrap(), block_on(long).unwrap());
        assert!(short >= Duration::from_millis(30) && short < long, "{short:?} {long:?}");
        assert!(long >= Duration::from_millis(120));
    }
}
