//! Requests that a server gives up on because its project moved under them.
//!
//! A server answers over a state of the whole project. When that state moves
//! before the answer is ready, the server refuses the request with the error
//! ContentModified. The refusal says nothing about the question. rust-analyzer
//! gives it to whatever is out while more of the project loads, and announces
//! nothing once it could answer.

use crate::host::lsp::LspResponseError;
use lsp_types::error_codes::CONTENT_MODIFIED;
use std::{future::Future, io, time::Duration};
use stoat_scheduler::Executor;

/// How long a server whose project moved gets before it is asked again.
const CONTENT_MODIFIED_RETRY: Duration = Duration::from_millis(500);

/// Send `ask` until the server answers for a project that held still, or refuses
/// for any other reason.
///
/// This is for the requests that the editor makes on its own. No key of the
/// reader repeats those, and each goes out once for a text and a view. The slot
/// that holds the task drops it when either has moved on, which ends the asking.
pub async fn until_settled<T, F>(executor: &Executor, mut ask: impl FnMut() -> F) -> io::Result<T>
where
    F: Future<Output = io::Result<T>>,
{
    loop {
        match ask().await {
            Err(err) if project_moved(&err) => executor.timer(CONTENT_MODIFIED_RETRY).await,
            answer => return answer,
        }
    }
}

fn project_moved(err: &io::Error) -> bool {
    err.get_ref()
        .and_then(|err| err.downcast_ref::<LspResponseError>())
        .is_some_and(|refusal| refusal.code == CONTENT_MODIFIED)
}

#[cfg(test)]
mod tests {
    use super::until_settled;
    use crate::host::lsp::LspResponseError;
    use lsp_types::error_codes::CONTENT_MODIFIED;
    use std::{io, sync::Arc};
    use stoat_scheduler::TestScheduler;

    #[test]
    fn a_server_is_asked_every_half_second_until_it_answers() {
        let scheduler = Arc::new(TestScheduler::new());
        let executor = scheduler.executor();
        let start = executor.now();
        let mut asked_at = Vec::new();

        let answer = scheduler.block_on(until_settled(&executor, || {
            asked_at.push((executor.now() - start).as_millis());
            let refused = asked_at.len() < 3;
            async move {
                match refused {
                    true => Err(io::Error::other(LspResponseError {
                        code: CONTENT_MODIFIED,
                        message: "content modified".to_string(),
                        data: None,
                    })),
                    false => Ok("settled"),
                }
            }
        }));

        assert_eq!(
            (answer.ok(), asked_at),
            (Some("settled"), vec![0, 500, 1000])
        );
    }
}
