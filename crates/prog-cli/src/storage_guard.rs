//! Turns panics of the embedded database into errors.
//!
//! redb checks pages when it repairs a file, not when it reads one, and panics
//! on contents it cannot interpret. A damaged store must be a readable error
//! for a command, and must never change the result of a shimmed tool or fail a
//! host hook. Every other panic keeps its normal behavior.

use std::{
    any::Any,
    future::Future,
    panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
    sync::{Mutex, PoisonError},
    task::Poll,
};

use prog_core::{CoreError, Result};

static DATABASE_PANIC: Mutex<Option<String>> = Mutex::new(None);

/// Keep database panics off stderr and remember what they said.
pub(crate) fn install_panic_hook() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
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

pub(crate) fn guard<T>(operation: impl FnOnce() -> T) -> Result<T> {
    catch_unwind(AssertUnwindSafe(operation)).map_err(to_error)
}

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
    use super::is_database_source;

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
