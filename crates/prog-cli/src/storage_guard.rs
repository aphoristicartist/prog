//! Turns panics of the embedded database into errors.
//!
//! redb checks pages when it repairs a file, not when it reads one, and panics
//! on contents it cannot interpret. A damaged store must be a readable error
//! for a command. Any other panic of a command keeps its normal behavior.
//!
//! Recording a shimmed tool and answering a host hook are different: the tool
//! has already run, and the host did not ask for prog. There every panic, from
//! any part of prog, ends only the recording or the hook, without a message.

use std::{
    any::Any,
    cell::Cell,
    future::Future,
    panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
    sync::{Mutex, PoisonError},
    task::Poll,
};

use prog_core::{CoreError, Result};

static DATABASE_PANIC: Mutex<Option<String>> = Mutex::new(None);

thread_local! {
    /// True while this thread does work whose panics nobody should see.
    static QUIET: Cell<bool> = const { Cell::new(false) };
}

/// Run `operation` with panic messages turned off, and catch any panic.
fn catch_quietly<T>(operation: impl FnOnce() -> T) -> Result<T> {
    let before = QUIET.replace(true);
    let result = catch_unwind(AssertUnwindSafe(operation));
    QUIET.set(before);
    result.map_err(|panic| {
        let message = panic
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| panic.downcast_ref::<&str>().copied())
            .unwrap_or("unknown panic");
        CoreError::storage(format!("recording stopped: {message}"))
    })
}

/// Keep database panics off stderr and remember what they said.
pub(crate) fn install_panic_hook() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if QUIET.get() {
            return;
        }
        let from_database = info
            .location()
            .is_some_and(|location| is_database_source(location.file()));
        if from_database {
            let payload = info.payload();
            let message = payload
                .downcast_ref::<String>()
                .map(String::as_str)
                .or_else(|| payload.downcast_ref::<&str>().copied())
                .unwrap_or("the database could not read a page")
                .to_string();
            *DATABASE_PANIC
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = Some(message);
        } else {
            default_hook(info);
        }
    }));
}

/// Cargo unpacks a registry crate into `<name>-<version>/`.
fn is_database_source(file: &str) -> bool {
    file.split(['/', '\\']).any(|part| {
        part.strip_prefix("redb-")
            .is_some_and(|version| version.starts_with(|ch: char| ch.is_ascii_digit()))
    })
}

fn to_error(panic: Box<dyn Any + Send>) -> CoreError {
    let message = DATABASE_PANIC
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
    match message {
        Some(message) => CoreError::StorageDamaged(message),
        None => resume_unwind(panic),
    }
}

/// Answer a host hook. No panic may fail the host or print anything.
pub(crate) fn guard<T>(operation: impl FnOnce() -> T) -> Result<T> {
    catch_quietly(operation)
}

/// Record a tool that has already run. No panic may change its exit code or
/// add to its output.
pub(crate) async fn guard_recording<T>(operation: impl Future<Output = Result<T>>) -> Result<T> {
    let mut operation = std::pin::pin!(operation);
    std::future::poll_fn(|context| {
        catch_quietly(|| operation.as_mut().poll(context))
            .unwrap_or_else(|panic| Poll::Ready(Err(panic)))
    })
    .await
}

/// Run a command. Only panics of the database become errors.
pub(crate) async fn guard_async<T>(operation: impl Future<Output = T>) -> Result<T> {
    let mut operation = std::pin::pin!(operation);
    std::future::poll_fn(|context| {
        match catch_unwind(AssertUnwindSafe(|| operation.as_mut().poll(context))) {
            Ok(poll) => poll.map(Ok),
            Err(panic) => Poll::Ready(Err(to_error(panic))),
        }
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_panic_ends_a_recording_or_a_hook_and_nothing_else() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let recorded: Result<()> = runtime.block_on(guard_recording(async {
            // The panic comes after the recording was suspended once.
            tokio::task::yield_now().await;
            assert!(QUIET.get(), "the panic hook must stay silent");
            panic!("byte index 13 is not a char boundary")
        }));
        let error = recorded.unwrap_err().to_string();
        assert!(error.contains("char boundary"), "{error}");
        assert!(guard(|| -> u8 { panic!("hook") }).is_err());
        assert!(!QUIET.get());

        assert_eq!(
            runtime.block_on(guard_recording(async { Ok(7) })).unwrap(),
            7
        );
        assert_eq!(guard(|| 7).unwrap(), 7);

        // A command still fails loudly.
        let command = catch_unwind(AssertUnwindSafe(|| {
            runtime.block_on(guard_async(async { panic!("command") }))
        }));
        assert!(command.map(|result: Result<()>| result.is_err()).is_err());
    }

    #[test]
    fn only_the_database_crate_is_recognized() {
        assert!(is_database_source(
            "/home/u/.cargo/registry/src/index.crates.io-1/redb-4.1.0/src/types.rs"
        ));
        for file in [
            "crates/prog-core/src/store.rs",
            "/work/redb-tools/src/main.rs",
            "/work/redb/src/main.rs",
        ] {
            assert!(!is_database_source(file), "{file}");
        }
    }
}
