use crate::{BackgroundExecutor, Task};
use std::{
    borrow::Cow,
    fmt::Debug,
    future::Future,
    ops::Deref,
    panic::Location,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::SeqCst},
    },
    task,
    time::Duration,
};

/// Logs an error on `Result` and converts it into `Option<T>`.
pub trait ResultExt<E> {
    type Ok;

    #[track_caller]
    fn log_err(self) -> Option<Self::Ok>;

    #[track_caller]
    fn log_with_level(self, level: log::Level) -> Option<Self::Ok>;
}

impl<T, E: Debug> ResultExt<E> for Result<T, E> {
    type Ok = T;

    #[track_caller]
    fn log_err(self) -> Option<T> {
        self.log_with_level(log::Level::Error)
    }

    #[track_caller]
    fn log_with_level(self, level: log::Level) -> Option<T> {
        match self {
            Ok(value) => Some(value),
            Err(error) => {
                let loc = Location::caller();
                log::log!(level, "{}:{}: {:?}", loc.file(), loc.line(), error);
                None
            }
        }
    }
}

/// Logs an error returned by a fallible future.
pub trait TryFutureExt {
    fn log_tracked_err(self, location: Location<'static>) -> impl Future<Output = ()>
    where
        Self: Sized;
}

impl<F, T, E> TryFutureExt for F
where
    F: Future<Output = Result<T, E>>,
    E: Debug,
{
    fn log_tracked_err(self, location: Location<'static>) -> impl Future<Output = ()> {
        async move {
            if let Err(error) = self.await {
                log::error!("{}:{}: {:?}", location.file(), location.line(), error);
            }
        }
    }
}

/// Panics in debug builds and logs an error in release builds.
#[macro_export]
macro_rules! debug_panic {
    ($($arg:tt)*) => {
        if cfg!(debug_assertions) {
            panic!($($arg)*);
        } else {
            log::error!($($arg)*);
        }
    };
}
#[allow(unused_imports)]
pub use crate::debug_panic;

/// Evaluates a block returning `Option<T>` or `Result<T, E>`.
#[macro_export]
macro_rules! maybe {
    ($block:block) => {
        (|| $block)()
    };
}
#[allow(unused_imports)]
pub use crate::maybe;

/// Post-increment helper matching `value++`.
#[inline]
pub fn post_inc<T: Copy + From<u8> + std::ops::AddAssign>(value: &mut T) -> T {
    let prev = *value;
    *value += T::from(1u8);
    prev
}

/// Runs `f` and prints its duration when `ZED_MEASUREMENTS` is set, as `gpui_util` does.
/// `oploop/bench/uiframes.py` counts these lines.
#[inline]
pub fn measure<R>(label: &str, f: impl FnOnce() -> R) -> R {
    let start = std::time::Instant::now();
    let result = f();
    measured(label, start);
    result
}

/// The zero of the times that a bench compares between lines.
pub static MEASURING_SINCE: std::sync::LazyLock<std::time::Instant> = std::sync::LazyLock::new(std::time::Instant::now);

/// Prints the time since `start` when `ZED_MEASUREMENTS` is set.
pub fn measured(label: &str, start: std::time::Instant) {
    static ENABLED: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| std::env::var_os("ZED_MEASUREMENTS").is_some_and(|v| v == "1" || v == "true"));
    if *ENABLED {
        eprintln!("{label}: {:?}", start.elapsed());
    }
}

/// Executes a closure when dropped unless explicitly aborted.
pub struct Deferred<F: FnOnce()>(Option<F>);

impl<F: FnOnce()> Deferred<F> {
    pub fn abort(mut self) {
        self.0 = None;
    }
}

impl<F: FnOnce()> Drop for Deferred<F> {
    fn drop(&mut self) {
        if let Some(f) = self.0.take() {
            f();
        }
    }
}

pub fn defer<F: FnOnce()>(f: F) -> Deferred<F> {
    Deferred(Some(f))
}

/// Borrowed or `Arc`-owned slice/str, matching `gpui_util::arc_cow::ArcCow`.
pub mod arc_cow {
    use super::*;

    /// Borrowed or `Arc`-owned value.
    pub enum ArcCow<'a, T: ?Sized + 'a> {
        /// Borrowed reference.
        Borrowed(&'a T),
        /// Reference-counted owned value.
        Owned(Arc<T>),
    }

    // PRISM PATCH 68: these compare the value, as upstream does, and not whether
    // it is borrowed or owned. `SharedString` is `Borrow<str>`, so a map needs it.
    impl<T: ?Sized + PartialEq> PartialEq for ArcCow<'_, T> {
        fn eq(&self, other: &Self) -> bool {
            **self == **other
        }
    }

    impl<T: ?Sized + Eq> Eq for ArcCow<'_, T> {}

    impl<T: ?Sized + PartialOrd> PartialOrd for ArcCow<'_, T> {
        fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
            (**self).partial_cmp(&**other)
        }
    }

    impl<T: ?Sized + Ord> Ord for ArcCow<'_, T> {
        fn cmp(&self, other: &Self) -> std::cmp::Ordering {
            (**self).cmp(&**other)
        }
    }

    impl<T: ?Sized + std::hash::Hash> std::hash::Hash for ArcCow<'_, T> {
        fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
            (**self).hash(state)
        }
    }

    impl<T: ?Sized> Clone for ArcCow<'_, T> {
        fn clone(&self) -> Self {
            match self {
                Self::Borrowed(b) => Self::Borrowed(b),
                Self::Owned(o) => Self::Owned(Arc::clone(o)),
            }
        }
    }

    impl<T: ?Sized> Deref for ArcCow<'_, T> {
        type Target = T;

        fn deref(&self) -> &Self::Target {
            match self {
                Self::Borrowed(b) => b,
                Self::Owned(o) => o,
            }
        }
    }

    impl<T: ?Sized> AsRef<T> for ArcCow<'_, T> {
        fn as_ref(&self) -> &T {
            self
        }
    }

    impl<T: ?Sized + Debug> Debug for ArcCow<'_, T> {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            (**self).fmt(f)
        }
    }

    impl<T: ?Sized + std::fmt::Display> std::fmt::Display for ArcCow<'_, T> {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            (**self).fmt(f)
        }
    }

    impl<'a> From<&'a str> for ArcCow<'a, str> {
        fn from(value: &'a str) -> Self {
            Self::Borrowed(value)
        }
    }

    impl From<String> for ArcCow<'static, str> {
        fn from(value: String) -> Self {
            Self::Owned(Arc::from(value))
        }
    }

    impl From<Arc<str>> for ArcCow<'static, str> {
        fn from(value: Arc<str>) -> Self {
            Self::Owned(value)
        }
    }

    impl From<Cow<'static, str>> for ArcCow<'static, str> {
        fn from(value: Cow<'static, str>) -> Self {
            match value {
                Cow::Borrowed(b) => Self::Borrowed(b),
                Cow::Owned(o) => Self::Owned(Arc::from(o)),
            }
        }
    }
}

/// Strips Windows verbatim `\\?\` prefixes for Shell APIs.
pub mod paths {
    use super::*;

    pub struct SanitizedPath(PathBuf);

    impl SanitizedPath {
        pub fn new(path: &Path) -> Self {
            let s = path.to_string_lossy();
            let cleaned = if let Some(unc) = s.strip_prefix(r"\\?\UNC\") {
                PathBuf::from(format!(r"\\{unc}"))
            } else if let Some(rest) = s.strip_prefix(r"\\?\") {
                PathBuf::from(rest)
            } else {
                path.to_path_buf()
            };
            Self(cleaned)
        }
    }

    impl std::fmt::Display for SanitizedPath {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "{}", self.0.display())
        }
    }
}

pub mod command {
    pub fn new_std_command(program: impl AsRef<std::ffi::OsStr>) -> std::process::Command {
        #[allow(clippy::disallowed_methods)]
        let mut cmd = std::process::Command::new(program);
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        cmd
    }
}

/// A helper trait for building complex objects with imperative conditionals in a fluent style.
pub trait FluentBuilder {
    /// Imperatively modify self with the given closure.
    fn map<U>(self, f: impl FnOnce(Self) -> U) -> U
    where
        Self: Sized,
    {
        f(self)
    }

    /// Conditionally modify self with the given closure.
    fn when(self, condition: bool, then: impl FnOnce(Self) -> Self) -> Self
    where
        Self: Sized,
    {
        self.map(|this| if condition { then(this) } else { this })
    }

    /// Conditionally modify self with the given closure.
    fn when_else(
        self,
        condition: bool,
        then: impl FnOnce(Self) -> Self,
        else_fn: impl FnOnce(Self) -> Self,
    ) -> Self
    where
        Self: Sized,
    {
        self.map(|this| if condition { then(this) } else { else_fn(this) })
    }

    /// Conditionally unwrap and modify self with the given closure, if the given option is Some.
    fn when_some<T>(self, option: Option<T>, then: impl FnOnce(Self, T) -> Self) -> Self
    where
        Self: Sized,
    {
        self.map(|this| {
            if let Some(value) = option {
                then(this, value)
            } else {
                this
            }
        })
    }
    /// Conditionally unwrap and modify self with the given closure, if the given option is None.
    fn when_none<T>(self, option: &Option<T>, then: impl FnOnce(Self) -> Self) -> Self
    where
        Self: Sized,
    {
        self.map(|this| if option.is_some() { this } else { then(this) })
    }
}

/// Extensions for Future types that provide additional combinators and utilities.
pub trait FutureExt {
    /// Requires a Future to complete before the specified duration has elapsed.
    /// Similar to tokio::timeout.
    fn with_timeout(self, timeout: Duration, executor: &BackgroundExecutor) -> WithTimeout<Self>
    where
        Self: Sized;
}

impl<T: Future> FutureExt for T {
    fn with_timeout(self, timeout: Duration, executor: &BackgroundExecutor) -> WithTimeout<Self>
    where
        Self: Sized,
    {
        WithTimeout {
            future: self,
            timer: executor.timer(timeout),
        }
    }
}

#[pin_project::pin_project]
pub struct WithTimeout<T> {
    #[pin]
    future: T,
    #[pin]
    timer: Task<()>,
}

#[derive(Debug, thiserror::Error)]
#[error("Timed out before future resolved")]
/// Error returned by with_timeout when the timeout duration elapsed before the future resolved
pub struct Timeout;

impl<T: Future> Future for WithTimeout<T> {
    type Output = Result<T::Output, Timeout>;

    fn poll(self: Pin<&mut Self>, cx: &mut task::Context) -> task::Poll<Self::Output> {
        let this = self.project();

        if let task::Poll::Ready(output) = this.future.poll(cx) {
            task::Poll::Ready(Ok(output))
        } else if this.timer.poll(cx).is_ready() {
            task::Poll::Ready(Err(Timeout))
        } else {
            task::Poll::Pending
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
/// Uses smol executor to run a given future no longer than the timeout specified.
/// Note that this won't "rewind" on `cx.executor().advance_clock` call, truly waiting for the timeout to elapse.
pub async fn smol_timeout<F, T>(timeout: Duration, f: F) -> Result<T, ()>
where
    F: Future<Output = T>,
{
    let timer = async {
        smol::Timer::after(timeout).await;
        Err(())
    };
    let future = async move { Ok(f.await) };
    smol::future::FutureExt::race(timer, future).await
}

/// Increment the given atomic counter if it is not zero.
/// Return the new value of the counter.
pub(crate) fn atomic_incr_if_not_zero(counter: &AtomicUsize) -> usize {
    let mut loaded = counter.load(SeqCst);
    loop {
        if loaded == 0 {
            return 0;
        }
        match counter.compare_exchange_weak(loaded, loaded + 1, SeqCst, SeqCst) {
            Ok(x) => return x + 1,
            Err(actual) => loaded = actual,
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::TestAppContext;

    use super::*;

    #[gpui::test]
    async fn test_with_timeout(cx: &mut TestAppContext) {
        Task::ready(())
            .with_timeout(Duration::from_secs(1), &cx.executor())
            .await
            .expect("Timeout should be noop");

        let long_duration = Duration::from_secs(6000);
        let short_duration = Duration::from_secs(1);
        cx.executor()
            .timer(long_duration)
            .with_timeout(short_duration, &cx.executor())
            .await
            .expect_err("timeout should have triggered");

        let fut = cx
            .executor()
            .timer(long_duration)
            .with_timeout(short_duration, &cx.executor());
        cx.executor().advance_clock(short_duration * 2);
        futures::FutureExt::now_or_never(fut)
            .unwrap_or_else(|| panic!("timeout should have triggered"))
            .expect_err("timeout");
    }
}
