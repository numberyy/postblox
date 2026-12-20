//! Keeps a defect in one request or one account from stopping the rest.

use std::future::Future;
use std::panic::AssertUnwindSafe;

use futures::FutureExt;
use thiserror::Error;

/// The work ended with a panic. The panic itself is in the log.
#[derive(Debug, Error)]
#[error("postblox has a defect; `postbloxd.log` next to the database has the details")]
pub struct Defect;

/// Run work to its end, also when it panics. What the work shares with others
/// is in the database, where a transaction without an end has no effect.
///
/// # Errors
///
/// Returns [`Defect`] if the work panics.
pub async fn guard<T>(work: impl Future<Output = T>) -> Result<T, Defect> {
    AssertUnwindSafe(work)
        .catch_unwind()
        .await
        .map_err(|_| Defect)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_guard_gives_the_result_or_the_defect() {
        assert_eq!(guard(async { 1 }).await.unwrap(), 1);
        assert!(guard(async { panic!("test") }).await.is_err());
    }
}
